//! Log with optional path and metadata filtering, and provenance summaries.
//!
//! Path queries use the path-history index (`path_history`). Filters on
//! `extra` and `author` are applied to the changesets that walk yields, and
//! without a path they are answered with the `log-filter-v1` index
//! (`filter_log`), which skips stretches of history without a match.

use std::borrow::Cow;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};

use leep_core::api::{AgentStat, ChangesetInfo, HumanStat, LogSummaryEntry, ProvenanceResponse};
use leep_core::changeset::{EXTRA_AGENT_MODEL, EXTRA_AGENT_SESSION};
use leep_core::{Changeset, ChangesetId, Error, Hash, RepoPath, Result, TreeNode};

use crate::cursor::{
    self, CursorKind, Fingerprint, FrontierEntry, LogFrom, LogPageRaw, LogResume, MAX_FRONTIER,
};
use crate::derived::{decode_hash, DerivedKind, RootTree};
use crate::prefetch::ReadAhead;
use crate::Repo;

/// One `extra` predicate: the key must be present, and equal to `value` if
/// given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtraMatch {
    pub key: String,
    pub value: Option<String>,
}

impl ExtraMatch {
    /// Parse `key:value` (exact match) or `key` (present, any value). The
    /// split is at the first `:`.
    pub fn parse(s: &str) -> Result<Self> {
        let (key, value) = match s.split_once(':') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (s, None),
        };
        if key.is_empty() {
            return Err(Error::Invalid(format!("bad extra filter {s:?}: empty key")));
        }
        Ok(ExtraMatch {
            key: key.to_string(),
            value,
        })
    }
}

/// Metadata predicate for [`Repo::log_filtered`]; all parts are ANDed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogFilter {
    /// Case-insensitive substring of the author.
    pub author: Option<String>,
    pub extra: Vec<ExtraMatch>,
}

impl LogFilter {
    pub fn is_empty(&self) -> bool {
        self.author.is_none() && self.extra.is_empty()
    }

    pub fn matches(&self, cs: &Changeset) -> bool {
        if let Some(a) = &self.author {
            if !cs.author.to_lowercase().contains(&a.to_lowercase()) {
                return false;
            }
        }
        self.extra
            .iter()
            .all(|m| match (cs.extra.get(&m.key), &m.value) {
                (Some(have), Some(want)) => have == want,
                (Some(_), None) => true,
                (None, _) => false,
            })
    }
}

/// Iterative newest-first walk over all parents; histories are too deep to
/// recurse over. Reads ahead in batches (see [`ReadAhead`]) without changing
/// the order or the set of changesets it yields.
pub(crate) struct Walk {
    pub(crate) seen: HashSet<ChangesetId>,
    pub(crate) heap: BinaryHeap<(u64, ChangesetId)>,
    ahead: ReadAhead,
}

/// One changeset a [`Walk`] yields, with its root tree if it was read ahead.
pub(crate) struct Step {
    pub(crate) generation: u64,
    pub(crate) id: ChangesetId,
    pub(crate) cs: Changeset,
    pub(crate) root: Option<Hash>,
}

impl Walk {
    /// `roots`: also read ahead root trees. `want`: how many changesets the
    /// caller expects to visit, which bounds the first read-ahead.
    pub(crate) async fn start(
        repo: &Repo,
        id: ChangesetId,
        roots: bool,
        want: usize,
    ) -> Result<Self> {
        Walk::start_many(repo, &[id], roots, want).await
    }

    /// [`Walk::start`] from several changesets at once: a resumed page's
    /// queue (see [`crate::cursor::LogResume`]).
    pub(crate) async fn start_many(
        repo: &Repo,
        ids: &[ChangesetId],
        roots: bool,
        want: usize,
    ) -> Result<Self> {
        let mut ahead = ReadAhead::new(roots).walking_down();
        // From the newest start's generation if this process knows them
        // all, so the first batch can take the window below it.
        let at = ids
            .iter()
            .map(|id| repo.cached_generation(*id))
            .try_fold(0, |m, g| g.map(|g| m.max(g)))
            .unwrap_or(u64::MAX);
        ahead.ensure(repo, ids, at, want).await;
        let (mut seen, mut heap) = (HashSet::new(), BinaryHeap::new());
        for &id in ids {
            if seen.insert(id) {
                heap.push((ahead.generation(repo, id).await?, id));
            }
        }
        Ok(Walk { seen, heap, ahead })
    }

    /// What is still queued, as a page cursor carries it.
    pub(crate) fn rest(&self) -> Option<(Vec<FrontierEntry>, bool)> {
        (!self.heap.is_empty()).then(|| {
            let entries = self
                .heap
                .iter()
                .map(|&(_, id)| FrontierEntry::id(id))
                .collect();
            (entries, false)
        })
    }

    pub(crate) fn is_done(&self) -> bool {
        self.heap.is_empty()
    }

    /// The next changeset; `want` as in [`Walk::start`], counting this one.
    pub(crate) async fn next(&mut self, repo: &Repo, want: usize) -> Result<Option<Step>> {
        let Some((generation, cid)) = self.heap.pop() else {
            return Ok(None);
        };
        self.ahead.ensure(repo, &[cid], generation, want).await;
        let (cs, root) = self.ahead.take(cid);
        let cs = match cs {
            Some(cs) => cs,
            None => repo.get_changeset(cid).await?,
        };
        // A parent whose generation is known is only queued: it is read
        // with the guesses near the walk, or asked for when it pops. Read
        // now, one parent per open branch would be held whatever the
        // read-ahead's limit.
        let new: Vec<ChangesetId> = cs
            .parents
            .iter()
            .copied()
            .filter(|p| !self.seen.contains(p))
            .filter(|p| self.ahead.known_generation(repo, *p).is_none())
            .collect();
        self.ahead.ensure(repo, &new, generation, want).await;
        for &p in &cs.parents {
            if self.seen.insert(p) {
                self.heap.push((self.ahead.generation(repo, p).await?, p));
            }
        }
        Ok(Some(Step {
            generation,
            id: cid,
            cs,
            root,
        }))
    }
}

/// What a log page asks for, besides its size and cursor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogParams {
    /// Only changesets that changed this file or directory.
    pub path: Option<String>,
    /// Follow the file `path` across renames (needs `path`).
    pub follow: bool,
    pub filter: LogFilter,
}

/// One page of a log, and the cursor for the next if the walk did not end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogPage<E = ChangesetInfo> {
    pub entries: Vec<E>,
    pub next: Option<String>,
}

/// What a log page keeps of each changeset it takes: the whole of it
/// ([`ChangesetInfo`]), or a [`LogSummaryEntry`] made as it is taken, so a
/// page of summaries never holds the changes of the changesets on it. The
/// walks, their order and their cursors are the same for both.
pub trait LogEntry: Send + Sync + 'static {
    /// The entry for `info`, as the page answers it.
    fn keep(info: ChangesetInfo) -> Self;
    fn id(&self) -> ChangesetId;
    fn generation(&self) -> u64;
    /// For walks that read the root trees of a page's entries at its end.
    fn set_root_tree(&mut self, root: Hash);
}

impl LogEntry for ChangesetInfo {
    fn keep(info: ChangesetInfo) -> Self {
        info
    }
    fn id(&self) -> ChangesetId {
        self.id
    }
    fn generation(&self) -> u64 {
        self.generation
    }
    fn set_root_tree(&mut self, root: Hash) {
        self.root_tree = root;
    }
}

impl LogEntry for LogSummaryEntry {
    fn keep(info: ChangesetInfo) -> Self {
        info.into()
    }
    fn id(&self) -> ChangesetId {
        self.id
    }
    fn generation(&self) -> u64 {
        self.generation
    }
    fn set_root_tree(&mut self, root: Hash) {
        self.root_tree = root;
    }
}

/// Everything that decides which walk a log runs and what it yields; the
/// page size is left out, so pages may differ in size.
pub(crate) fn log_fingerprint(id: ChangesetId, p: &LogParams) -> Fingerprint {
    let mut extra: Vec<(&str, Option<&str>)> = p
        .filter
        .extra
        .iter()
        .map(|m| (m.key.as_str(), m.value.as_deref()))
        .collect();
    extra.sort_unstable();
    extra.dedup();
    let query = (
        id,
        norm(p.path.as_deref()),
        p.follow,
        p.filter.author.as_deref(),
        extra,
    );
    Fingerprint::of(CursorKind::Log, &query)
}

/// A log's or provenance's path, normalised; `None` for the root.
pub(crate) fn norm(path: Option<&str>) -> Option<Cow<'_, str>> {
    path.map(leep_core::path::normalize)
        .filter(|p| !p.is_empty())
}

#[derive(Default)]
struct Tally {
    changesets: u64,
    files: HashSet<RepoPath>,
    first: i64,
    last: i64,
}

impl Tally {
    fn add(&mut self, cs: &Changeset, prefix: &str) {
        if self.changesets == 0 {
            (self.first, self.last) = (cs.timestamp, cs.timestamp);
        }
        self.first = self.first.min(cs.timestamp);
        self.last = self.last.max(cs.timestamp);
        self.changesets += 1;
        self.files
            .extend(cs.changes.keys().filter(|p| p.is_within(prefix)).cloned());
    }
}

impl Repo {
    /// Ancestors of `id` (inclusive, all parents), newest first by generation
    /// then id. With `path`, only changesets that changed that file or
    /// directory relative to their first parent.
    pub async fn log(
        &self,
        id: ChangesetId,
        path: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ChangesetInfo>> {
        self.log_filtered(id, path, limit, &LogFilter::default())
            .await
    }

    /// One page of the log [`LogParams`] describe, newest first, resuming
    /// after the page that returned the cursor `after`. Concatenated pages
    /// equal one walk of the whole log. `Invalid` if `after` is malformed,
    /// names unknown changesets or was made for a different query.
    pub async fn log_page(
        &self,
        id: ChangesetId,
        params: &LogParams,
        limit: usize,
        after: Option<&str>,
    ) -> Result<LogPage> {
        self.log_page_as(id, params, limit, after).await
    }

    /// [`Repo::log_page`] keeping entries of type `E`.
    pub async fn log_page_as<E: LogEntry>(
        &self,
        id: ChangesetId,
        params: &LogParams,
        limit: usize,
        after: Option<&str>,
    ) -> Result<LogPage<E>> {
        let scan_first = crate::filter_log::SCAN_FIRST;
        self.log_page_with(id, params, limit, after, MAX_FRONTIER, scan_first)
            .await
    }

    /// [`Repo::log_page`] carrying at most `max_frontier` queued changesets
    /// in a cursor (tests force the fallback with 0), and scanning
    /// `scan_first` changesets before a filter uses its index.
    pub(crate) async fn log_page_with<E: LogEntry>(
        &self,
        id: ChangesetId,
        params: &LogParams,
        limit: usize,
        after: Option<&str>,
        max_frontier: usize,
        scan_first: usize,
    ) -> Result<LogPage<E>> {
        let (at, from) = self.log_resume(id, params, after).await?;
        self.log_page_at(id, at, params, limit, &from, max_frontier, scan_first)
            .await
    }

    /// Where a log page of `id` starts: the changeset the walk is of (`id`,
    /// unless an earlier page answered at another and its cursor pins it,
    /// ADR 0058) and the walk's queue.
    pub(crate) async fn log_resume(
        &self,
        id: ChangesetId,
        params: &LogParams,
        after: Option<&str>,
    ) -> Result<(ChangesetId, LogFrom)> {
        let fp = log_fingerprint(id, params);
        let Some(text) = after else {
            return Ok((id, LogFrom::tip()));
        };
        let resume: LogResume = cursor::decode(text, CursorKind::Log, fp)?;
        let (at, resume) = match resume {
            LogResume::Pinned { at, inner } => {
                if matches!(*inner, LogResume::Pinned { .. }) {
                    return Err(Error::Invalid("bad cursor: pinned twice".into()));
                }
                match self.generation(at).await {
                    Ok(_) => {}
                    Err(Error::NotFound(_)) => {
                        return Err(Error::Invalid(
                            "bad cursor: it names an unknown changeset".into(),
                        ))
                    }
                    Err(e) => return Err(e),
                }
                (at, *inner)
            }
            r => (id, r),
        };
        self.check_resume(&resume, params.follow).await?;
        Ok((at, LogFrom::from(resume)))
    }

    /// One page of the log of `at`, from `from`, whose cursor is made for
    /// the query on `id` (pinning `at` when it differs).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn log_page_at<E: LogEntry>(
        &self,
        id: ChangesetId,
        at: ChangesetId,
        params: &LogParams,
        limit: usize,
        from: &LogFrom,
        max_frontier: usize,
        scan_first: usize,
    ) -> Result<LogPage<E>> {
        let fp = log_fingerprint(id, params);
        let path = norm(params.path.as_deref());
        let filter = &params.filter;
        let raw: LogPageRaw<E> = if params.follow {
            let path = path
                .as_deref()
                .ok_or_else(|| Error::Invalid("follow needs a file path".into()))?;
            self.log_follow_from(at, path, limit, filter, from).await?
        } else {
            match path.as_deref() {
                Some(path) => self.log_indexed_from(at, path, limit, filter, from).await?,
                None if filter.is_empty() => {
                    self.log_scan_from(at, None, limit, filter, from).await?
                }
                None => {
                    self.log_by_filter_from(at, limit, filter, scan_first, from)
                        .await?
                }
            }
        };
        let pin = |r: LogResume| {
            if at == id {
                r
            } else {
                LogResume::Pinned {
                    at,
                    inner: Box::new(r),
                }
            }
        };
        let next = match (raw.rest, raw.entries.last()) {
            (Some((mut entries, indexed)), Some(last)) => {
                // Heap order is arbitrary; sorted, equal walks give equal text.
                entries.sort_by(|a, b| (a.id, &a.name).cmp(&(b.id, &b.name)));
                let below = LogResume::Below {
                    generation: last.generation(),
                    id: last.id(),
                };
                let frontier = (entries.len() <= max_frontier)
                    .then(|| {
                        cursor::encode(
                            CursorKind::Log,
                            fp,
                            &pin(LogResume::Frontier { entries, indexed }),
                        )
                    })
                    .flatten();
                Some(match frontier {
                    Some(text) => text,
                    None => cursor::encode(CursorKind::Log, fp, &pin(below))
                        .expect("a fixed-size cursor fits"),
                })
            }
            _ => None,
        };
        Ok(LogPage {
            entries: raw.entries,
            next,
        })
    }

    /// Reject a decoded log cursor that no walk of this query could have
    /// made: unknown changesets (queued or in a bound), or parts of another
    /// walk's state.
    async fn check_resume(&self, resume: &LogResume, follow: bool) -> Result<()> {
        let bad = |why: &str| Error::Invalid(format!("bad cursor: {why}"));
        let LogResume::Frontier { entries, indexed } = resume else {
            return Ok(());
        };
        if entries.is_empty() || entries.len() > MAX_FRONTIER {
            return Err(bad("wrong number of queued changesets"));
        }
        // One round trip for the generations a cold cache lacks, not one
        // per id; an unknown id is only not cached, and fails below.
        let ids: Vec<ChangesetId> = entries
            .iter()
            .flat_map(|e| {
                let bound = e.bound.iter().flat_map(|&(_, stop, first)| [stop, first]);
                std::iter::once(e.id).chain(bound)
            })
            .collect();
        self.prefetch_generations(&ids).await;
        for e in entries {
            if e.name.is_some() != follow {
                return Err(bad("it belongs to a different query"));
            }
            if let Some(name) = &e.name {
                RepoPath::new(name.as_str()).map_err(|_| bad("bad path"))?;
            }
            if e.bound.is_some() && !indexed {
                return Err(bad("bound outside the indexed walk"));
            }
            // A bound's stop and first parent are read as the walk goes on;
            // unknown, they would end it later with a 404 or not at all.
            let bound = e.bound.iter().flat_map(|&(_, stop, first)| [stop, first]);
            for id in std::iter::once(e.id).chain(bound) {
                match self.generation(id).await {
                    Ok(_) => {}
                    Err(Error::NotFound(_)) => return Err(bad("it names an unknown changeset")),
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    /// [`Repo::log`] keeping only changesets that satisfy `filter`. `limit`
    /// counts matches, not changesets scanned.
    pub async fn log_filtered(
        &self,
        id: ChangesetId,
        path: Option<&str>,
        limit: usize,
        filter: &LogFilter,
    ) -> Result<Vec<ChangesetInfo>> {
        match norm(path).as_deref() {
            Some(path) => self.log_indexed(id, path, limit, filter).await,
            None if filter.is_empty() => self.log_scan(id, None, limit, filter).await,
            None => self.log_by_filter(id, limit, filter).await,
        }
    }

    /// Reference implementation of [`Repo::log_filtered`]: scans every
    /// ancestor and compares its entry at `path` with its first parent's.
    /// Linear in history, so it only serves as the oracle for the index in
    /// tests and as the baseline in benchmarks.
    #[doc(hidden)]
    pub async fn log_scan(
        &self,
        id: ChangesetId,
        path: Option<&str>,
        limit: usize,
        filter: &LogFilter,
    ) -> Result<Vec<ChangesetInfo>> {
        Ok(self
            .log_scan_from(id, path, limit, filter, &LogFrom::tip())
            .await?
            .entries)
    }

    /// [`Repo::log_scan`] from `from`, returning what is still queued.
    pub(crate) async fn log_scan_from<E: LogEntry>(
        &self,
        id: ChangesetId,
        path: Option<&str>,
        limit: usize,
        filter: &LogFilter,
        from: &LogFrom,
    ) -> Result<LogPageRaw<E>> {
        let path = norm(path);
        let path = path.as_deref();
        let mut out = Vec::new();
        // Without a filter every changeset visited is returned, so the walk
        // can read ahead exactly as far as `limit`; with one, as far as it may.
        let want = |found: usize| match (path, filter.is_empty(), from.below) {
            (None, true, None) => limit - found,
            _ => usize::MAX,
        };
        // A metadata filter alone may skip most changesets, so their root
        // trees are not read ahead; the matches' are read in one batch at the
        // end instead.
        let read_roots = path.is_some() || filter.is_empty();
        let mut later = Vec::new();
        let mut walk = match &from.seeds {
            Some(seeds) => {
                let ids: Vec<ChangesetId> = seeds.iter().map(|e| e.id).collect();
                Walk::start_many(self, &ids, read_roots, want(0)).await?
            }
            None => Walk::start(self, id, read_roots, want(0)).await?,
        };
        while out.len() < limit {
            let Some(Step {
                generation,
                id: cid,
                cs,
                root,
            }) = walk.next(self, want(out.len())).await?
            else {
                break;
            };
            // Cheap metadata test first; the path test reads trees.
            if !from.admits(generation, cid) || !filter.matches(&cs) {
                continue;
            }
            let root_tree = match root {
                Some(r) => r,
                None if read_roots => self.root_tree(cid).await?,
                None => {
                    later.push(out.len());
                    TreeNode::empty_hash()
                }
            };
            if let Some(path) = path {
                self.note_root(cid, root_tree);
                let scope: Vec<ChangesetId> = std::iter::once(cid)
                    .chain(cs.parents.first().copied())
                    .collect();
                let same = Repo::under(
                    &scope,
                    Box::pin(async {
                        let parent_tree = match cs.parents.first() {
                            Some(p) => self.root_tree(*p).await?,
                            None => TreeNode::empty_hash(),
                        };
                        Ok::<_, Error>(
                            root_tree == parent_tree
                                || self.entry_at(root_tree, path).await?
                                    == self.entry_at(parent_tree, path).await?,
                        )
                    }),
                )
                .await?;
                if same {
                    continue;
                }
            }
            out.push(E::keep(ChangesetInfo {
                id: cid,
                changeset: cs,
                generation,
                root_tree,
                path_at: None,
                renamed: None,
                created_by: None,
            }));
        }
        let ids: Vec<ChangesetId> = later.iter().map(|&i| out[i].id()).collect();
        for (i, root) in later.into_iter().zip(self.root_trees(&ids).await?) {
            out[i].set_root_tree(root);
        }
        Ok(LogPageRaw {
            entries: out,
            rest: walk.rest(),
        })
    }

    /// Root trees of `ids` with one batched read, deriving any not stored.
    pub(crate) async fn root_trees(&self, ids: &[ChangesetId]) -> Result<Vec<Hash>> {
        let keys: Vec<Hash> = ids.iter().map(|id| id.0).collect();
        let read = self.meta().get_derived_many(RootTree::NAME, &keys);
        let rows = match crate::read_stats::round(u64::from(!keys.is_empty()), read).await {
            Ok(rows) if rows.len() == ids.len() => rows,
            _ => vec![None; ids.len()],
        };
        let mut out = Vec::with_capacity(ids.len());
        for (id, row) in ids.iter().zip(rows) {
            out.push(match row.as_deref().map(decode_hash) {
                Some(Ok(h)) => h,
                _ => self.root_tree(*id).await?,
            });
        }
        self.note_roots(ids.iter().copied().zip(&out));
        Ok(out)
    }

    /// Summarize which agents and humans made the changesets reachable from
    /// `id`, scanning at most `limit` of them newest first. With `prefix`,
    /// only changesets whose own changes touch it count.
    pub async fn provenance(
        &self,
        id: ChangesetId,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<ProvenanceResponse> {
        let prefix = norm(prefix);
        let prefix = prefix.as_deref().unwrap_or("");
        let mut agents: HashMap<(String, Option<String>), Tally> = HashMap::new();
        let mut humans: HashMap<String, Tally> = HashMap::new();
        let mut walk = Walk::start(self, id, false, limit).await?;
        let mut scanned = 0u64;
        while (scanned as usize) < limit {
            let Some(Step { cs, .. }) = walk.next(self, limit - scanned as usize).await? else {
                break;
            };
            scanned += 1;
            if !cs.changes.keys().any(|p| p.is_within(prefix)) {
                continue;
            }
            let model = cs.extra.get(EXTRA_AGENT_MODEL);
            let session = cs.extra.get(EXTRA_AGENT_SESSION);
            if model.is_some() || session.is_some() {
                let key = (
                    model.cloned().unwrap_or_else(|| "unknown".into()),
                    session.cloned(),
                );
                agents.entry(key).or_default().add(&cs, prefix);
            } else {
                humans
                    .entry(cs.author.clone())
                    .or_default()
                    .add(&cs, prefix);
            }
        }
        let by_count = |a: &(u64, String), b: &(u64, String)| b.0.cmp(&a.0).then(a.1.cmp(&b.1));
        let mut agents: Vec<_> = agents
            .into_iter()
            .map(|((model, session), t)| AgentStat {
                model,
                session,
                changesets: t.changesets,
                files_touched: t.files.len() as u64,
                first: t.first,
                last: t.last,
            })
            .collect();
        agents.sort_by(|a, b| {
            by_count(
                &(a.changesets, format!("{}\0{:?}", a.model, a.session)),
                &(b.changesets, format!("{}\0{:?}", b.model, b.session)),
            )
        });
        let mut humans: Vec<_> = humans
            .into_iter()
            .map(|(author, t)| HumanStat {
                author,
                changesets: t.changesets,
                files_touched: t.files.len() as u64,
                first: t.first,
                last: t.last,
            })
            .collect();
        humans.sort_by(|a, b| {
            by_count(
                &(a.changesets, a.author.clone()),
                &(b.changesets, b.author.clone()),
            )
        });
        Ok(ProvenanceResponse {
            agents,
            humans,
            scanned,
            truncated: !walk.is_done(),
        })
    }
}

/// Keep only `agent.*` keys.
pub(crate) fn agent_keys(extra: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    extra
        .iter()
        .filter(|(k, _)| k.starts_with("agent."))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[cfg(test)]
mod read_ahead_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::{FileChange, FileKind, Hash, MetaStore, RefLogEntry, RefUpdateContext, Result};

    use super::*;

    /// Counts reads, and with `fail_batches` refuses the batched ones, so the
    /// walk must fall back to single reads.
    struct Probe {
        inner: Arc<dyn MetaStore>,
        fail_batches: bool,
        singles: AtomicUsize,
        batches: AtomicUsize,
        /// Changesets asked for by batched reads.
        batched: AtomicUsize,
        /// Changesets asked for, one by one and in batches.
        changesets: AtomicUsize,
        /// Refuse every `nth` batched read but those of skiplists, by turns
        /// at once and after a while; the others take a while each. 0: none.
        nth: AtomicUsize,
        asked: AtomicUsize,
        refused: AtomicUsize,
        /// Reads out now, and the most there were at once.
        out: AtomicUsize,
        most_out: AtomicUsize,
        /// A changeset whose row reads as damaged: any read of it fails.
        damaged: std::sync::Mutex<Option<ChangesetId>>,
        /// Reads that failed on it.
        damaged_reads: AtomicUsize,
        /// How often each changeset was answered.
        reads: std::sync::Mutex<HashMap<ChangesetId, usize>>,
        /// Changesets each read within a budget answered, in call order.
        within: std::sync::Mutex<Vec<usize>>,
    }

    /// A read that is out.
    struct Out<'a>(&'a Probe);

    impl Drop for Out<'_> {
        fn drop(&mut self) {
            self.0.out.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl Probe {
        fn out(&self) -> Out<'_> {
            let now = self.out.fetch_add(1, Ordering::Relaxed) + 1;
            self.most_out.fetch_max(now, Ordering::Relaxed);
            Out(self)
        }

        fn damaged(&self, ids: &[ChangesetId]) -> Result<()> {
            let bad = *self.damaged.lock().unwrap();
            if bad.is_some_and(|b| ids.contains(&b)) {
                self.damaged_reads.fetch_add(1, Ordering::Relaxed);
                return Err(Error::Storage("damaged changeset row".into()));
            }
            Ok(())
        }

        async fn refuse_nth(&self) -> Result<()> {
            let nth = self.nth.load(Ordering::Relaxed);
            if nth == 0 {
                return Ok(());
            }
            let n = self.asked.fetch_add(1, Ordering::Relaxed) + 1;
            let refuse = n.is_multiple_of(nth);
            if !refuse || (n / nth).is_multiple_of(2) {
                tokio::time::sleep(Duration::from_millis(1 + n as u64 % 3)).await;
            }
            if refuse {
                self.refused.fetch_add(1, Ordering::Relaxed);
                return Err(Error::Storage("one batch refused".into()));
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl MetaStore for Probe {
        async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
            self.inner.put_changeset(cs).await
        }
        async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
            let _out = self.out();
            self.singles.fetch_add(1, Ordering::Relaxed);
            self.changesets.fetch_add(1, Ordering::Relaxed);
            self.damaged(std::slice::from_ref(id))?;
            let got = self.inner.get_changeset(id).await?;
            if got.is_some() {
                *self.reads.lock().unwrap().entry(*id).or_default() += 1;
            }
            Ok(got)
        }
        async fn get_changesets_within(
            &self,
            ids: &[ChangesetId],
            budget: usize,
        ) -> Result<Vec<Option<Changeset>>> {
            let mut all = self.get_changesets(ids).await?;
            all.truncate(leep_core::store::within_prefix(
                all.iter().map(Option::as_ref),
                budget,
            ));
            self.within.lock().unwrap().push(all.len());
            let mut reads = self.reads.lock().unwrap();
            for (id, _) in ids.iter().zip(&all).filter(|(_, c)| c.is_some()) {
                *reads.entry(*id).or_default() += 1;
            }
            Ok(all)
        }
        async fn get_changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>> {
            let _out = self.out();
            self.batches.fetch_add(1, Ordering::Relaxed);
            self.batched.fetch_add(ids.len(), Ordering::Relaxed);
            self.changesets.fetch_add(ids.len(), Ordering::Relaxed);
            if self.fail_batches {
                return Err(Error::Storage("no batches".into()));
            }
            self.refuse_nth().await?;
            self.damaged(ids)?;
            self.inner.get_changesets(ids).await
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
            name: &str,
            expected: Option<ChangesetId>,
            new: Option<ChangesetId>,
            ctx: &RefUpdateContext,
        ) -> Result<bool> {
            self.inner.cas_ref_logged(name, expected, new, ctx).await
        }
        async fn find_lands(
            &self,
            name: &str,
            ids: &[leep_core::LandId],
        ) -> Result<Vec<Option<leep_core::LandRecord>>> {
            self.inner.find_lands(name, ids).await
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
        async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
            let _out = self.out();
            self.singles.fetch_add(1, Ordering::Relaxed);
            self.inner.get_derived(kind, key).await
        }
        async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
            let _out = self.out();
            self.batches.fetch_add(1, Ordering::Relaxed);
            if self.fail_batches {
                return Err(Error::Storage("no batches".into()));
            }
            if kind != "skiplist" {
                self.refuse_nth().await?;
            }
            self.inner.get_derived_many(kind, keys).await
        }
        async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
            self.inner.put_derived(kind, key, value).await
        }
        async fn delete_derived_kind(&self, kind: &str) -> Result<u64> {
            self.inner.delete_derived_kind(kind).await
        }

        async fn cas_derived(
            &self,
            kind: &str,
            key: &Hash,
            expected: Option<&[u8]>,
            new: Bytes,
        ) -> Result<bool> {
            self.inner.cas_derived(kind, key, expected, new).await
        }
    }

    fn probe(fail_batches: bool) -> (Repo, Arc<Probe>) {
        let p = Arc::new(Probe {
            inner: Arc::new(MemoryMetaStore::new()),
            fail_batches,
            singles: AtomicUsize::new(0),
            batches: AtomicUsize::new(0),
            batched: AtomicUsize::new(0),
            changesets: AtomicUsize::new(0),
            nth: AtomicUsize::new(0),
            asked: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
            out: AtomicUsize::new(0),
            most_out: AtomicUsize::new(0),
            damaged: std::sync::Mutex::new(None),
            damaged_reads: AtomicUsize::new(0),
            reads: std::sync::Mutex::new(HashMap::new()),
            within: std::sync::Mutex::new(Vec::new()),
        });
        (Repo::new(Arc::new(MemoryBlobStore::new()), p.clone()), p)
    }

    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n
        }
    }

    /// A random DAG: a main line, side branches off recent changesets,
    /// merges of two or three parents and, early on, a few extra roots. The
    /// last id is the main line's head (it also appears earlier).
    async fn random_dag(r: &Repo, rng: &mut Lcg, n: usize) -> Vec<ChangesetId> {
        let mut ids: Vec<ChangesetId> = Vec::new();
        let mut main: Option<ChangesetId> = None;
        for i in 0..n {
            let len = ids.len();
            let (parents, on_main) = match (main, rng.below(100)) {
                (None, _) => (vec![], true),
                (Some(_), 0..=2) if len < n / 10 => (vec![], false),
                (Some(m), 3..=27) => {
                    let mut ps = vec![m];
                    for _ in 0..1 + rng.below(2) {
                        let p = ids[len - 1 - rng.below(len.min(30))];
                        if !ps.contains(&p) {
                            ps.push(p);
                        }
                    }
                    (ps, true)
                }
                (Some(_), 28..=60) => (vec![ids[len - 1 - rng.below(len.min(30))]], false),
                (Some(m), _) => (vec![m], true),
            };
            let data = format!("{i}");
            let content = r.blobs().put(Bytes::from(data.clone())).await.unwrap();
            let changes = BTreeMap::from([(
                RepoPath::new(format!("d{}/f", rng.below(4))).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: data.len() as u64,
                },
            )]);
            let mut extra = BTreeMap::new();
            if rng.below(3) == 0 {
                extra.insert(EXTRA_AGENT_MODEL.to_string(), format!("m{}", rng.below(2)));
            }
            let cs = Changeset {
                parents,
                author: ["ann", "bob", "cy"][rng.below(3)].into(),
                timestamp: i as i64,
                message: format!("c{i}"),
                changes,
                extra,
            };
            let id = r.create_changeset(cs).await.unwrap();
            if on_main {
                main = Some(id);
            }
            ids.push(id);
        }
        ids.push(main.expect("n > 0"));
        ids
    }

    /// The walk as it was before reading ahead: one changeset, then each new
    /// parent's generation, one at a time.
    async fn serial_log(
        r: &Repo,
        id: ChangesetId,
        limit: usize,
        filter: &LogFilter,
    ) -> Result<Vec<ChangesetInfo>> {
        let mut seen = HashSet::from([id]);
        let mut heap = BinaryHeap::from([(r.generation(id).await?, id)]);
        let mut out = Vec::new();
        while out.len() < limit {
            let Some((generation, cid)) = heap.pop() else {
                break;
            };
            let cs = r.get_changeset(cid).await?;
            for &p in &cs.parents {
                if seen.insert(p) {
                    heap.push((r.generation(p).await?, p));
                }
            }
            if !filter.matches(&cs) {
                continue;
            }
            out.push(ChangesetInfo {
                id: cid,
                root_tree: r.root_tree(cid).await?,
                changeset: cs,
                generation,
                path_at: None,
                renamed: None,
                created_by: None,
            });
        }
        Ok(out)
    }

    fn filters() -> Vec<LogFilter> {
        let extra = |s: &str| LogFilter {
            author: None,
            extra: vec![ExtraMatch::parse(s).unwrap()],
        };
        vec![
            LogFilter::default(),
            LogFilter {
                author: Some("BOB".into()),
                extra: vec![],
            },
            extra(EXTRA_AGENT_MODEL),
            extra(&format!("{EXTRA_AGENT_MODEL}:m1")),
            LogFilter {
                author: Some("nobody".into()),
                extra: vec![],
            },
        ]
    }

    /// A path's log on a cold handle, which reads ahead of its walk, against
    /// the scan of every ancestor: branches, merges of several parents and
    /// extra roots, whole and in pages, plain and filtered.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_log_read_ahead_matches_the_scan_on_random_dags() {
        for seed in 1..=8u64 {
            let mut rng = Lcg(seed);
            let (r, _) = probe(false);
            let ids = random_dag(&r, &mut rng, 150 + 40 * seed as usize).await;
            let tip = *ids.last().unwrap();
            let side = ids[ids.len() - 2 - rng.below(20)];
            for path in ["d0/f", "d1", "d3/f", "d9/f"] {
                for id in [tip, side] {
                    for filter in filters() {
                        let want = r
                            .log_scan(id, Some(path), usize::MAX, &filter)
                            .await
                            .unwrap();
                        for limit in [1, 9, 20, 50, usize::MAX] {
                            let cold = Repo::new(r.blobs().clone(), r.meta().clone());
                            let got = cold.log_filtered(id, Some(path), limit, &filter).await;
                            let n = want.len().min(limit);
                            assert_eq!(got.unwrap(), want[..n], "seed {seed}, {path}, {limit}");
                        }
                        let params = LogParams {
                            path: Some(path.into()),
                            follow: false,
                            filter,
                        };
                        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
                        let (mut paged, mut after) = (Vec::new(), None);
                        loop {
                            let page = cold.log_page(id, &params, 23, after.as_deref()).await;
                            let page = page.unwrap();
                            paged.extend(page.entries);
                            after = page.next;
                            if after.is_none() {
                                break;
                            }
                        }
                        assert_eq!(paged, want, "seed {seed}, {path}, in pages");
                    }
                }
            }
        }
    }

    /// `n` changesets in a line, by two authors, that change `a/busy` where
    /// `busy` says so and something else otherwise.
    async fn line(r: &Repo, n: usize, busy: impl Fn(usize) -> bool) -> ChangesetId {
        let mut tip = None;
        for i in 0..n {
            let data = format!("{i}");
            let content = r.blobs().put(Bytes::from(data.clone())).await.unwrap();
            let path = if busy(i) { "a/busy" } else { "a/other" };
            let change = FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: data.len() as u64,
            };
            let cs = Changeset {
                parents: tip.into_iter().collect(),
                author: ["ann", "ann", "bob"][i % 3].into(),
                timestamp: i as i64,
                message: format!("c{i}"),
                changes: BTreeMap::from([(RepoPath::new(path).unwrap(), change)]),
                extra: BTreeMap::new(),
            };
            tip = Some(r.create_changeset(cs).await.unwrap());
        }
        // Derives the index, so that a cold handle only reads it.
        r.log(tip.unwrap(), Some("a/busy"), 1).await.unwrap();
        tip.unwrap()
    }

    fn by_bob() -> LogFilter {
        LogFilter {
            author: Some("bob".into()),
            extra: vec![],
        }
    }

    /// A busy file's log does not wait for a read per change: its history is
    /// followed in many places at once and the reads go out in batches.
    #[tokio::test]
    async fn a_busy_files_log_waits_for_few_reads() {
        let (r, _) = probe(false);
        let tip = line(&r, 1200, |i| i % 2 == 0).await;
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let (log, reads) =
            crate::read_stats::measure(cold.log(tip, Some("a/busy"), usize::MAX)).await;
        assert_eq!(log.unwrap().len(), 600);
        assert!(reads.rounds < 300, "{reads:?} for 600 changes");
    }

    /// How far down to read ahead is guessed from how often the path changed.
    /// Where it was quiet lately and busy before, the guess is far off for a
    /// while: that must cost neither the same steps again and again, nor many
    /// round trips, nor many changesets a short log does not need.
    #[tokio::test]
    async fn a_path_that_was_busier_before_is_read_about_once() {
        use crate::path_history::read_ahead_tests::walk_all;
        let (r, p) = probe(false);
        let tip = line(&r, 6000, |i| i < 3000 || i % 50 == 0).await;
        for filter in [LogFilter::default(), by_bob()] {
            let all = r.log_scan(tip, Some("a/busy"), usize::MAX, &filter).await;
            let all = all.unwrap();
            // The whole log walks 3,060 changes; its first 200 entries 200,
            // or 600 where the filter lets one in three through.
            let share = if filter.is_empty() { 1 } else { 3 };
            for (limit, most) in [(usize::MAX, 3400), (200, 600 * share)] {
                let cold = Repo::new(r.blobs().clone(), r.meta().clone());
                p.changesets.store(0, Ordering::Relaxed);
                let log = cold.log_filtered(tip, Some("a/busy"), limit, &filter);
                let (got, reads) = crate::read_stats::measure(log).await;
                assert_eq!(got.unwrap(), all[..all.len().min(limit)]);
                let read = p.changesets.load(Ordering::Relaxed);
                let at = format!("{read} changesets read, {reads:?}, {limit}, {filter:?}");
                assert!(read < most, "{at}");
                assert!(reads.rounds < 900, "{at}");
            }
            let cold = Repo::new(r.blobs().clone(), r.meta().clone());
            let walk = walk_all(&cold, tip, "a/busy", &filter).await;
            assert_eq!(walk.yielded, 3060);
            // No step twice.
            assert!(walk.prepared <= walk.yielded, "{walk:?}, {filter:?}");
        }
    }

    /// Reading ahead only prepares steps: when none of its reads succeed the
    /// walk reads each step itself, and the log is the same.
    #[tokio::test]
    async fn a_path_log_goes_on_when_reading_ahead_fails() {
        let (r, _) = probe(true);
        let tip = line(&r, 300, |i| i % 2 == 0).await;
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let got = cold.log(tip, Some("a/busy"), 100).await.unwrap();
        let want = r
            .log_scan(tip, Some("a/busy"), 100, &LogFilter::default())
            .await
            .unwrap();
        assert_eq!(got, want);
    }

    /// The same when only some of its reads fail, once the followers are on
    /// their way: a follower stops where a read failed and keeps no step it
    /// did not finish, and those that wait for the same batches go on. The
    /// clock is paused, so a log that waits for nothing runs into the limit.
    #[tokio::test(start_paused = true)]
    async fn a_path_log_goes_on_when_some_reads_ahead_fail() {
        let (r, p) = probe(false);
        let tip = line(&r, 1500, |i| i % 2 == 0).await;
        for filter in [LogFilter::default(), by_bob()] {
            let want = r.log_scan(tip, Some("a/busy"), usize::MAX, &filter).await;
            let want = want.unwrap();
            for nth in 1..=12 {
                for first in 0..nth {
                    p.nth.store(nth, Ordering::Relaxed);
                    p.asked.store(first, Ordering::Relaxed);
                    p.refused.store(0, Ordering::Relaxed);
                    let cold = Repo::new(r.blobs().clone(), r.meta().clone());
                    let log = cold.log_filtered(tip, Some("a/busy"), usize::MAX, &filter);
                    let at = format!("refusing every {nth}th batch from {first}, {filter:?}");
                    let got = tokio::time::timeout(Duration::from_secs(3600), log)
                        .await
                        .unwrap_or_else(|_| panic!("no answer, {at}"));
                    assert!(got.unwrap() == want, "another log, {at}");
                    let refused = p.refused.load(Ordering::Relaxed);
                    assert!(refused > 2, "{refused} refused, {at}");
                }
            }
        }
    }

    /// A path log has two reads out at most, one of index rows and one of
    /// changesets, so it takes no more than two connections of the pool.
    #[tokio::test(start_paused = true)]
    async fn a_path_log_has_two_reads_out_at_most() {
        let mut most = 0;
        for seed in 0..=6u64 {
            let (r, p) = probe(false);
            let tip = match seed {
                0 => line(&r, 1500, |i| i % 2 == 0).await,
                _ => {
                    let ids = random_dag(&r, &mut Lcg(seed), 700).await;
                    *ids.last().unwrap()
                }
            };
            let path = if seed == 0 { "a/busy" } else { "d1" };
            // Every batch takes a while, and none is refused.
            p.nth.store(usize::MAX, Ordering::Relaxed);
            for filter in [LogFilter::default(), by_bob()] {
                let cold = Repo::new(r.blobs().clone(), r.meta().clone());
                p.most_out.store(0, Ordering::Relaxed);
                let log = cold.log_filtered(tip, Some(path), usize::MAX, &filter);
                log.await.unwrap();
                let at_once = p.most_out.load(Ordering::Relaxed);
                assert!(at_once <= 2, "seed {seed}: {at_once} reads out at once");
                most = most.max(at_once);
            }
        }
        assert_eq!(most, 2, "no log read ahead");
    }

    /// Other reads may come while a log reads ahead: it stops after the
    /// batches that are out, goes on alone, and the log is the same. Whatever
    /// becomes of a log, it is counted no longer than it runs.
    #[tokio::test(start_paused = true)]
    async fn a_path_log_stops_reading_ahead_when_the_server_fills_up() {
        use crate::read_load::ReadLoad;
        let (r, p) = probe(false);
        let tip = line(&r, 1500, |i| i % 2 == 0).await;
        // Every batch takes a while, and none is refused.
        p.nth.store(usize::MAX, Ordering::Relaxed);
        for filter in [LogFilter::default(), by_bob()] {
            let want = r.log_scan(tip, Some("a/busy"), usize::MAX, &filter).await;
            let want = want.unwrap();
            let quiet = Repo::new(r.blobs().clone(), r.meta().clone());
            p.asked.store(0, Ordering::Relaxed);
            let got = quiet.log_filtered(tip, Some("a/busy"), usize::MAX, &filter);
            assert!(got.await.unwrap() == want);
            let all = p.asked.load(Ordering::Relaxed);
            assert!(all > 40, "{all} batches of a log alone");
            for fill_at in [1, 2, 5, 9, 14] {
                let load = Arc::new(ReadLoad::with_most(1));
                let mut cold = Repo::new(r.blobs().clone(), r.meta().clone());
                cold.read_load = load.clone();
                p.asked.store(0, Ordering::Relaxed);
                let fill = async {
                    while p.asked.load(Ordering::Relaxed) < fill_at {
                        tokio::time::sleep(Duration::from_micros(100)).await;
                    }
                    load.enter()
                };
                let log = cold.log_filtered(tip, Some("a/busy"), usize::MAX, &filter);
                let (got, other) = futures_util::join!(log, fill);
                assert!(got.unwrap() == want, "another log, full at {fill_at}");
                let batches = p.asked.load(Ordering::Relaxed);
                // Every follower ends the step it is at, which takes some.
                assert!(
                    batches <= fill_at + 14,
                    "{batches} batches, full at {fill_at}"
                );
                assert!(load.spare(), "only the other read is counted");
                drop(other);
            }
        }
        let load = Arc::new(ReadLoad::with_most(0));
        let mut cold = Repo::new(r.blobs().clone(), r.meta().clone());
        cold.read_load = load.clone();
        let mut log = Box::pin(cold.log(tip, Some("a/busy"), 10));
        assert!(futures_util::poll!(&mut log).is_pending());
        assert!(!load.spare());
        drop(log);
        assert!(load.spare());
    }

    #[tokio::test]
    async fn batched_log_matches_the_serial_walk_on_random_dags() {
        for seed in 1..=8u64 {
            let mut rng = Lcg(seed);
            let (r, _) = probe(seed % 4 == 0);
            let n = 40 + rng.below(260);
            let ids = random_dag(&r, &mut rng, n).await;
            if seed % 3 == 0 {
                // Rows the read-ahead misses are derived again on demand.
                r.meta().delete_derived_kind("root_tree").await.unwrap();
                r.meta().delete_derived_kind("skiplist").await.unwrap();
            }
            let mut tips = vec![*ids.last().unwrap()];
            for _ in 0..3 {
                tips.push(ids[rng.below(ids.len())]);
            }
            for &tip in &tips {
                for filter in filters() {
                    for limit in [0, 1, 2, 7, 40, 255, 256, 257, usize::MAX] {
                        let want = serial_log(&r, tip, limit, &filter).await.unwrap();
                        let got = r.log_filtered(tip, None, limit, &filter).await.unwrap();
                        assert_eq!(
                            got, want,
                            "seed {seed}, tip {tip}, limit {limit}, {filter:?}"
                        );
                    }
                }
                // Every changeset the walk can reach, in the serial order,
                // whatever it is told to expect.
                let all = serial_log(&r, tip, usize::MAX, &LogFilter::default())
                    .await
                    .unwrap();
                for want in [1, 3, 64, usize::MAX] {
                    let mut walk = Walk::start(&r, tip, want % 2 == 0, want).await.unwrap();
                    let mut order = Vec::new();
                    while let Some(s) = walk.next(&r, want).await.unwrap() {
                        order.push((s.generation, s.id));
                    }
                    let serial: Vec<_> = all.iter().map(|i| (i.generation, i.id)).collect();
                    assert_eq!(order, serial, "seed {seed}, tip {tip}, want {want}");
                }
            }
        }
    }

    #[tokio::test]
    async fn provenance_is_unchanged_by_reading_ahead() {
        let mut rng = Lcg(42);
        let (r, _) = probe(false);
        let ids = random_dag(&r, &mut rng, 150).await;
        let (plain, _) = probe(true);
        let plain_ids = random_dag(&plain, &mut Lcg(42), 150).await;
        assert_eq!(ids, plain_ids);
        let tip = *ids.last().unwrap();
        for limit in [0, 1, 10, 149, 1000] {
            for prefix in [None, Some("d1")] {
                assert_eq!(
                    r.provenance(tip, prefix, limit).await.unwrap(),
                    plain.provenance(tip, prefix, limit).await.unwrap(),
                    "limit {limit}, prefix {prefix:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn missing_changesets_fail_as_before() {
        let missing = ChangesetId(Hash::of_blob(b"not stored"));
        let (r, _) = probe(false);
        for limit in [0, 1, 10] {
            let err = r.log(missing, None, limit).await.unwrap_err();
            let want = serial_log(&r, missing, limit, &LogFilter::default())
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), want.to_string());
        }
    }

    /// A log of changesets too wide for a batch's bytes reads each batch up
    /// to where they run out, guesses the rest again, and holds about five
    /// batches' allowance however many it expects to visit (three before it
    /// stops guessing, and two lanes read on top); the answer and the single
    /// reads are as with narrow ones.
    #[tokio::test]
    async fn a_log_of_wide_changesets_reads_ahead_within_bytes() {
        use crate::prefetch::BATCH_BYTES;
        let (r, p) = probe(false);
        let msg = "w".repeat(200 << 10);
        let mut chain: Vec<ChangesetId> = Vec::new();
        for n in 0..300 {
            let ps: Vec<ChangesetId> = chain.last().copied().into_iter().collect();
            let body = n.to_string();
            chain.push(crate::tests::commit(&r, &ps, &[("f", Some(&*body))], &msg).await);
        }
        let one = leep_core::heap_size::changeset_held(&r.get_changeset(chain[0]).await.unwrap());
        let tip = *chain.last().unwrap();
        let (singles, batches) = (
            p.singles.load(Ordering::Relaxed),
            p.batches.load(Ordering::Relaxed),
        );
        let mut walk = Walk::start(&r, tip, false, chain.len()).await.unwrap();
        let (mut seen, mut most) = (Vec::new(), 0);
        while let Some(step) = walk.next(&r, chain.len() - seen.len()).await.unwrap() {
            most = most.max(walk.ahead.held());
            seen.push(step.id);
        }
        chain.reverse();
        assert_eq!(seen, chain);
        assert!(most <= 5 * BATCH_BYTES + 2 * one, "{most}");
        assert!(most >= BATCH_BYTES, "{most}");
        assert_eq!(
            p.singles.load(Ordering::Relaxed),
            singles,
            "no single reads"
        );
        let batches = p.batches.load(Ordering::Relaxed) - batches;
        let per = BATCH_BYTES / one;
        // Four batched calls a batch: changesets, generations, roots and
        // skiplists.
        assert!(
            batches <= 4 * (2 * chain.len().div_ceil(per) + 2),
            "{batches} reads of {per}"
        );
    }

    /// A damaged row past where a read's answer ends can fail the whole
    /// batched read (the default reads every id; SQLite and Postgres when
    /// they decode it in a part side by side). The read-ahead then leaves
    /// the walk to read singly, and a walk that stops before the damaged
    /// changeset answers everything before it.
    #[tokio::test]
    async fn a_damaged_changeset_read_ahead_fails_no_step_before_it() {
        let (r, p) = probe(false);
        let mut chain: Vec<ChangesetId> = Vec::new();
        for n in 0..400 {
            let ps: Vec<ChangesetId> = chain.last().copied().into_iter().collect();
            let body = n.to_string();
            chain.push(crate::tests::commit(&r, &ps, &[("f", Some(&*body))], "m").await);
        }
        let tip = *chain.last().unwrap();
        *p.damaged.lock().unwrap() = Some(chain[chain.len() - 111]);
        let want: Vec<ChangesetId> = chain.iter().rev().take(100).copied().collect();
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let mut walk = Walk::start(&cold, tip, false, chain.len()).await.unwrap();
        let mut seen = Vec::new();
        while seen.len() < want.len() {
            let step = walk.next(&cold, chain.len() - seen.len()).await.unwrap();
            seen.push(step.expect("a step").id);
        }
        assert_eq!(seen, want);
        assert!(
            p.damaged_reads.load(Ordering::Relaxed) > 0,
            "a batch read ahead to the damaged changeset"
        );
    }

    /// The same for range derivation's reads: when the read within its
    /// budget fails on a damaged row past the budget, the changesets up to
    /// the budget are read singly, and the damaged one is not.
    #[tokio::test]
    async fn a_read_within_falls_back_to_single_reads_up_to_its_budget() {
        let (r, p) = probe(false);
        let mut chain: Vec<ChangesetId> = Vec::new();
        for n in 0..10 {
            let ps: Vec<ChangesetId> = chain.last().copied().into_iter().collect();
            let body = n.to_string();
            chain.push(crate::tests::commit(&r, &ps, &[("f", Some(&*body))], "m").await);
        }
        let mut first = Vec::new();
        for &id in &chain[..3] {
            first.push(r.get_changeset(id).await.unwrap());
        }
        let budget: usize = first.iter().map(leep_core::heap_size::changeset_held).sum();
        *p.damaged.lock().unwrap() = Some(chain[7]);
        let got = crate::derived::get_changesets_within(&r, &chain, budget)
            .await
            .unwrap();
        assert_eq!(got, first);
        assert_eq!(p.damaged_reads.load(Ordering::Relaxed), 1, "the batch only");
    }

    /// A history that merges many old branches: each second parent is
    /// guessed just below its merge and read long before the walk gets down
    /// to it. Held until then, enough of them used to stop the guessing,
    /// and the log read one changeset per round trip; now they are let go
    /// and read again when the walk is near, not at once (which read them
    /// over and over).
    #[tokio::test]
    async fn a_log_of_many_old_merged_branches_keeps_reading_in_batches() {
        use crate::prefetch::BATCH_BYTES;
        let (r, p) = probe(false);
        let wide = "w".repeat(64 << 10);
        let mut line: Vec<ChangesetId> = Vec::new();
        for n in 0..400 {
            let ps: Vec<ChangesetId> = line.last().copied().into_iter().collect();
            let body = format!("base {n}");
            line.push(crate::tests::commit(&r, &ps, &[("f", Some(&*body))], &body).await);
        }
        let mut tip = *line.last().unwrap();
        for (n, &base) in line.iter().enumerate() {
            let body = format!("branch {n}");
            let msg = format!("{body} {wide}");
            let old = crate::tests::commit(&r, &[base], &[("b", Some(&*body))], &msg).await;
            let merge = format!("merge {n}");
            let msg = format!("{merge} {wide}");
            tip = crate::tests::commit(&r, &[tip, old], &[("m", Some(&*merge))], &msg).await;
        }
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let batches = p.batches.load(Ordering::Relaxed);
        let singles = p.singles.load(Ordering::Relaxed);
        let mut walk = Walk::start(&cold, tip, false, usize::MAX).await.unwrap();
        let (mut steps, mut most) = (0, 0);
        while walk.next(&cold, usize::MAX).await.unwrap().is_some() {
            most = most.max(walk.ahead.held());
            steps += 1;
        }
        assert_eq!(steps, 1200);
        let batches = p.batches.load(Ordering::Relaxed) - batches;
        let singles = p.singles.load(Ordering::Relaxed) - singles;
        assert!(singles < 10, "{singles} single reads");
        // Four batched calls a batch.
        assert!(batches < 4 * 60, "{batches} batched reads");
        assert!(most <= 5 * BATCH_BYTES, "{most}");
    }

    /// Many wide branches side by side, each a few allowances wide: the
    /// walk asks for the head of each when it visits the merge that names
    /// it, whatever is held, and past the limit it read one changeset per
    /// step until the branches joined. Main's read-ahead, which has no byte
    /// limit, reads these in batches too, and makes no single reads.
    #[tokio::test]
    async fn a_log_of_many_wide_branches_side_by_side_keeps_reading_in_batches() {
        let batch = 256 << 10;
        let _batch = crate::prefetch::TestBatchBytes::set(batch);
        let (r, p) = probe(false);
        let wide = "w".repeat(32 << 10);
        let base = crate::tests::commit(&r, &[], &[("f", Some("base"))], "base").await;
        let mut heads = Vec::new();
        for k in 0..40 {
            let mut head = base;
            for n in 0..8 {
                let body = format!("branch {k} {n}");
                let msg = format!("{body} {wide}");
                let file = format!("b{k}");
                head = crate::tests::commit(&r, &[head], &[(&*file, Some(&*body))], &msg).await;
            }
            heads.push(head);
        }
        let mut tip = heads[0];
        for (k, &head) in heads.iter().enumerate().skip(1) {
            let body = format!("merge {k}");
            tip = crate::tests::commit(&r, &[tip, head], &[("m", Some(&*body))], &body).await;
        }
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let batches = p.batches.load(Ordering::Relaxed);
        let singles = p.singles.load(Ordering::Relaxed);
        p.reads.lock().unwrap().clear();
        let mut walk = Walk::start(&cold, tip, false, usize::MAX).await.unwrap();
        let (mut steps, mut most) = (0, 0);
        while walk.next(&cold, usize::MAX).await.unwrap().is_some() {
            most = most.max(walk.ahead.held());
            steps += 1;
        }
        assert_eq!(steps, 1 + 40 * 8 + 39);
        let batches = p.batches.load(Ordering::Relaxed) - batches;
        let singles = p.singles.load(Ordering::Relaxed) - singles;
        assert!(singles < 10, "{singles} single reads, {batches} batched");
        // Four batched calls a batch, of about eight such changesets.
        assert!(batches < 4 * 80, "{batches} batched reads");
        let reads = p.reads.lock().unwrap();
        let again = reads.values().filter(|&&n| n > 1).count();
        let most_reads = reads.values().copied().max().unwrap_or(0);
        assert!(most_reads <= 2, "a changeset read {most_reads} times");
        assert!(again <= 80, "{again} read twice");
        assert!(most <= 5 * batch + (64 << 10), "{most}");
    }

    /// Wide old branch tips below a long line of small changesets: each is
    /// read with its merge, let go as the reach shrinks to the wide widths,
    /// and must not come back each time the small ones stretch the reach
    /// again. Each changeset is read at most twice.
    #[tokio::test]
    async fn wide_old_branches_below_small_changesets_are_read_at_most_twice() {
        let batch = 256 << 10;
        let _batch = crate::prefetch::TestBatchBytes::set(batch);
        let (r, p) = probe(false);
        let wide = "w".repeat(64 << 10);
        let mut line: Vec<ChangesetId> = Vec::new();
        for n in 0..300 {
            let ps: Vec<ChangesetId> = line.last().copied().into_iter().collect();
            let body = format!("line {n}");
            line.push(crate::tests::commit(&r, &ps, &[("f", Some(&*body))], &body).await);
        }
        let mut tip = *line.last().unwrap();
        let mut old = Vec::new();
        for k in 0..30 {
            let body = format!("old {k}");
            let msg = format!("{body} {wide}");
            let b =
                crate::tests::commit(&r, &[line[5 + 5 * k]], &[("o", Some(&*body))], &msg).await;
            old.push(b);
            let merge = format!("merge {k}");
            tip = crate::tests::commit(&r, &[tip, b], &[("m", Some(&*merge))], &merge).await;
            for n in 0..10 {
                let body = format!("top {k} {n}");
                tip = crate::tests::commit(&r, &[tip], &[("t", Some(&*body))], &body).await;
            }
        }
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        p.reads.lock().unwrap().clear();
        let mut walk = Walk::start(&cold, tip, false, usize::MAX).await.unwrap();
        let mut steps = 0;
        while walk.next(&cold, usize::MAX).await.unwrap().is_some() {
            steps += 1;
        }
        assert_eq!(steps, 300 + 30 * 12);
        let reads = p.reads.lock().unwrap();
        let most = reads.values().copied().max().unwrap_or(0);
        let old_reads: usize = old
            .iter()
            .map(|id| reads.get(id).copied().unwrap_or(0))
            .sum();
        assert!(
            most <= 2,
            "a changeset read {most} times; old tips {old_reads} reads"
        );
        assert!(old_reads <= 2 * old.len(), "{old_reads}");
    }

    /// Many wide old branch tips, each merged with ten small changesets
    /// above it: read with its merge, let go, and read again once the walk
    /// is halfway down to it, a tip is not let go again. The walk is then
    /// still above every merge below, so by the last merges nearly every
    /// tip is held a second time; at the limit the walk adds no guesses, so
    /// most of its reads answer one changeset, the parent it asks for, until
    /// it gets down to the tips. A known cost (ARCHITECTURE.md, "Log without
    /// a path"); this counts it, so a change that makes it worse shows. Every
    /// simple way found to defer the second reads made branches side by
    /// side let go and read again several times as many changesets.
    #[tokio::test]
    async fn many_wide_old_branch_tips_read_again_are_counted() {
        let batch = 256 << 10;
        let _batch = crate::prefetch::TestBatchBytes::set(batch);
        let (r, p) = probe(false);
        let mut line: Vec<ChangesetId> = Vec::new();
        for n in 0..300 {
            let ps: Vec<ChangesetId> = line.last().copied().into_iter().collect();
            let body = format!("line {n}");
            line.push(crate::tests::commit(&r, &ps, &[("f", Some(&*body))], &body).await);
        }
        let mut tip = *line.last().unwrap();
        for (k, &base) in line.iter().enumerate() {
            let body = format!("old {k}");
            // A twentieth of a batch to three twentieths.
            let msg = format!("{body} {}", "w".repeat((batch / 20) * (1 + k % 3)));
            let b = crate::tests::commit(&r, &[base], &[("o", Some(&*body))], &msg).await;
            let merge = format!("merge {k}");
            tip = crate::tests::commit(&r, &[tip, b], &[("m", Some(&*merge))], &merge).await;
            for n in 0..10 {
                let body = format!("top {k} {n}");
                tip = crate::tests::commit(&r, &[tip], &[("t", Some(&*body))], &body).await;
            }
        }
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let batches = p.batches.load(Ordering::Relaxed);
        let singles = p.singles.load(Ordering::Relaxed);
        p.reads.lock().unwrap().clear();
        p.within.lock().unwrap().clear();
        let mut walk = Walk::start(&cold, tip, false, usize::MAX).await.unwrap();
        let (mut steps, mut most) = (0, 0);
        while walk.next(&cold, usize::MAX).await.unwrap().is_some() {
            most = most.max(walk.ahead.held());
            steps += 1;
        }
        assert_eq!(steps, 300 + 300 * 12);
        let batches = p.batches.load(Ordering::Relaxed) - batches;
        let singles = p.singles.load(Ordering::Relaxed) - singles;
        let reads = p.reads.lock().unwrap();
        let most_reads = reads.values().copied().max().unwrap_or(0);
        assert!(most_reads <= 2, "a changeset read {most_reads} times");
        assert!(singles < 10, "{singles} single reads, {batches} batched");
        // Four batched calls a batch.
        assert!(batches < 4 * 140, "{batches} batched reads");
        assert!(most <= 5 * batch, "{most}");
        // Reads of changesets that answered one: most of them, here.
        let within = p.within.lock().unwrap();
        let ones = within.iter().filter(|&&n| n == 1).count();
        assert!(ones < 240, "{ones} of {} read one", within.len());
    }

    /// A walk of parents down a chain whose lower half it walked before
    /// reads none of that half again: what it needs of those is kept, so
    /// the read-ahead does not guess them.
    #[tokio::test]
    async fn a_walk_of_parents_does_not_read_again_what_it_kept() {
        let (r, p) = probe(false);
        let mut chain: Vec<ChangesetId> = Vec::new();
        for n in 0..600 {
            let ps: Vec<ChangesetId> = chain.last().copied().into_iter().collect();
            let body = format!("c {n}");
            chain.push(crate::tests::commit(&r, &ps, &[("f", Some(&*body))], &body).await);
        }
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let walk = |tip: ChangesetId| {
            let cold = cold.clone();
            async move {
                let mut reader = crate::ancestry::Reader::default();
                let mut g = reader.generations(&cold, &[tip], u64::MAX).await.unwrap()[0];
                let mut x = tip;
                let mut steps = 1;
                loop {
                    let ps = reader.parents(&cold, x, g).await.unwrap();
                    let Some(&first) = ps.first() else {
                        return steps;
                    };
                    g = reader.generations(&cold, &[first], g).await.unwrap()[0];
                    x = first;
                    steps += 1;
                }
            }
        };
        assert_eq!(walk(chain[299]).await, 300);
        p.reads.lock().unwrap().clear();
        assert_eq!(walk(chain[599]).await, 600);
        let reads = p.reads.lock().unwrap();
        let again: usize = chain[..300].iter().filter_map(|id| reads.get(id)).sum();
        assert_eq!(again, 0, "kept changesets read again");
    }

    #[tokio::test]
    async fn a_long_log_reads_in_batches() {
        let (r, p) = probe(false);
        let mut rng = Lcg(7);
        let ids = random_dag(&r, &mut rng, 2000).await;
        let tip = *ids.last().unwrap();
        let reachable = serial_log(&r, tip, usize::MAX, &LogFilter::default())
            .await
            .unwrap()
            .len();
        let (singles, batches) = (
            p.singles.load(Ordering::Relaxed),
            p.batches.load(Ordering::Relaxed),
        );
        let log = r.log(tip, None, usize::MAX).await.unwrap();
        assert_eq!(log.len(), reachable);
        let singles = p.singles.load(Ordering::Relaxed) - singles;
        let batches = p.batches.load(Ordering::Relaxed) - batches;
        assert_eq!(singles, 0, "everything came from batches");
        assert!(
            batches * 20 < reachable,
            "{batches} batched reads for {reachable} changesets"
        );
    }

    /// A server that has walked a stretch before knows its parents, root
    /// trees and generations, and asks a short log's whole window in one
    /// read; a cold one, and one whose rows the read-ahead misses, answer
    /// the same.
    #[tokio::test]
    async fn warm_walks_read_a_window_at_once_and_answer_the_same() {
        for seed in 1..=6u64 {
            let mut rng = Lcg(seed);
            let (r, _) = probe(false);
            let n = 40 + rng.below(300);
            let ids = random_dag(&r, &mut rng, n).await;
            if seed % 3 == 0 {
                r.meta().delete_derived_kind("root_tree").await.unwrap();
                r.meta().delete_derived_kind("skiplist").await.unwrap();
            }
            let mut tips = vec![*ids.last().unwrap()];
            for _ in 0..3 {
                tips.push(ids[rng.below(ids.len())]);
            }
            // A new handle on the same stores: nothing cached.
            let cold = Repo::new(r.blobs().clone(), r.meta().clone());
            for round in 0..2 {
                for &tip in &tips {
                    for filter in filters() {
                        for limit in [1, 2, 7, 40, 100, 257, usize::MAX] {
                            let want = serial_log(&r, tip, limit, &filter).await.unwrap();
                            let got = cold.log_filtered(tip, None, limit, &filter).await.unwrap();
                            assert_eq!(got, want, "seed {seed}, round {round}, limit {limit}");
                        }
                    }
                }
            }
        }
        // A linear stretch: cold, a window is read as the skiplists double
        // it; warm, in one read of the changesets alone.
        let (r, _) = probe(false);
        let mut tip = None;
        for i in 0..400 {
            let cs = Changeset {
                parents: tip.into_iter().collect(),
                author: "ann".into(),
                timestamp: i,
                message: format!("c{i}"),
                changes: BTreeMap::new(),
                extra: BTreeMap::new(),
            };
            tip = Some(r.create_changeset(cs).await.unwrap());
        }
        let tip = tip.unwrap();
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let (first, cold_reads) = crate::read_stats::measure(cold.log(tip, None, 100)).await;
        let (again, warm_reads) = crate::read_stats::measure(cold.log(tip, None, 100)).await;
        assert_eq!(first.unwrap(), again.unwrap());
        assert!(cold_reads.rounds > 3, "{cold_reads:?}");
        assert_eq!(
            (warm_reads.rounds, warm_reads.calls),
            (1, 1),
            "{warm_reads:?}"
        );
    }

    /// Long walks read several batches at once on their own tasks; the
    /// answer must not depend on that, and what they read beyond the end
    /// stays bounded by what the walk was told to expect.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_read_ahead_keeps_the_answer() {
        for (seed, fail) in [(5u64, false), (9, false), (13, true)] {
            let (r, p) = probe(fail);
            let mut rng = Lcg(seed);
            let ids = random_dag(&r, &mut rng, 2500).await;
            let tip = *ids.last().unwrap();
            for limit in [255, 300, 1000, 1700, usize::MAX] {
                let want = serial_log(&r, tip, limit, &LogFilter::default())
                    .await
                    .unwrap();
                let before = p.batched.load(Ordering::Relaxed);
                let got = r.log(tip, None, limit).await.unwrap();
                assert_eq!(got, want, "seed {seed}, limit {limit}");
                let read = p.batched.load(Ordering::Relaxed) - before;
                if !fail && limit != usize::MAX {
                    assert!(
                        read <= limit + limit / 2 + 512,
                        "seed {seed}: {read} changesets read for limit {limit}"
                    );
                }
            }
        }
    }
}
