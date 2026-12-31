//! Server-side code search over a revision (ADR 0014).
//!
//! Derived kinds make it fast: `blob-trigrams-v2` (the trigram set of one
//! text blob, whole or as a patch on a `blob-trigrams-keyframe-v2` row; ADR
//! 0102) and `tree-trigrams-v2` (a bloom filter over every trigram below a
//! directory, stored whole, as a saturated marker, or as a patch on a
//! `tree-trigrams-keyframe-v2` row; ADR 0094). A query names trigrams every
//! matching file must contain
//! ([`plan`]); directories and files that lack them are skipped unread, and
//! only the survivors are fetched and matched line by line. Both kinds are
//! keyed by content hash, so a revision shares rows with its parent for every
//! subtree and blob it did not touch.

pub(crate) mod filter_expiry;
pub(crate) mod index;
#[doc(hidden)]
pub mod plan;
pub mod retention;
pub(crate) mod tree_reads;
pub mod trigram;

#[cfg(test)]
pub(crate) mod retention_tests;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use futures_util::{stream, StreamExt};
use globset::{GlobBuilder, GlobMatcher};
use leep_core::api::{SearchMatch, SearchResponse, SearchStats};
use leep_core::{ChangesetId, Error, FileKind, Hash, RepoPath, Result, TreeEntry, TreeNode};

pub use index::{
    BLOB_KEYFRAME_KIND, BLOB_KIND, KEYFRAME_KIND, RETIRED_BLOB_KIND, RETIRED_TREE_KIND, TREE_KIND,
};
pub use trigram::MAX_INDEXED_BYTES;

use index::{Counters, PoolSlot, StoredBlobRow, StoredFilter, CONCURRENCY};
use plan::Compiled;
use trigram::is_text;

use crate::cursor::{self, CursorKind, Fingerprint, SearchPos};
use crate::Repo;

pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LIMIT: usize = 1000;
/// Bytes of blob content one search may fetch before it stops and reports
/// `truncated`. Bounds a query the index cannot narrow.
pub const DEFAULT_MAX_SCAN_BYTES: u64 = 256 << 20;

/// What to look for and where.
#[derive(Clone, Debug)]
pub struct SearchQuery {
    pub pattern: String,
    /// Treat `pattern` as a regular expression instead of a literal.
    pub regex: bool,
    pub case_insensitive: bool,
    /// Only files at or below this path; empty means the whole tree.
    pub path: String,
    /// `globset` pattern matched against the full path; `*` stays within one
    /// path level and `**` crosses levels.
    pub glob: Option<String>,
    /// Clamped to `1..=MAX_LIMIT`.
    pub limit: usize,
    pub max_scan_bytes: u64,
    /// False scans every file without consulting the index (the baseline the
    /// index must agree with).
    pub use_index: bool,
}

impl SearchQuery {
    pub fn new(pattern: impl Into<String>) -> Self {
        SearchQuery {
            pattern: pattern.into(),
            regex: false,
            case_insensitive: false,
            path: String::new(),
            glob: None,
            limit: DEFAULT_LIMIT,
            max_scan_bytes: DEFAULT_MAX_SCAN_BYTES,
            use_index: true,
        }
    }
}

/// Rows `derive_search` had to compute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchIndexReport {
    pub blob_rows: u64,
    pub tree_rows: u64,
}

struct FileRef {
    path: String,
    content: Hash,
    kind: FileKind,
    size: u64,
    /// The file's `blob-trigrams-v2` row (and its keyframe), when the walk
    /// read it with its directory's batch; `None` means look it up (and
    /// derive it if missing).
    row: Option<StoredBlobRow>,
    /// Lines up to this one were shown by an earlier page.
    skip_lines: u64,
}

enum Outcome {
    Pruned,
    Skipped {
        fetched: u64,
    },
    Scanned {
        fetched: u64,
        matches: Vec<SearchMatch>,
    },
}

impl Outcome {
    fn fetched(&self) -> u64 {
        match self {
            Outcome::Pruned => 0,
            Outcome::Skipped { fetched } | Outcome::Scanned { fetched, .. } => *fetched,
        }
    }
}

/// Path and glob restrictions, and where a resumed page starts.
struct Filter {
    glob: Option<GlobMatcher>,
    /// Leading directories every match of the glob lies under.
    glob_dir: String,
    /// A resumed page: only matches after this line of this path.
    after: Option<(String, u64)>,
}

impl Filter {
    fn new(glob: Option<&str>, after: Option<(String, u64)>) -> Result<Self> {
        let Some(g) = glob else {
            return Ok(Filter {
                glob: None,
                glob_dir: String::new(),
                after,
            });
        };
        let m = GlobBuilder::new(g)
            .literal_separator(true)
            .build()
            .map_err(|e| Error::Invalid(format!("bad glob {g:?}: {e}")))?
            .compile_matcher();
        let comps: Vec<&str> = g.split('/').collect();
        let glob_dir = comps[..comps.len() - 1]
            .iter()
            .take_while(|c| !c.contains(['*', '?', '[', ']', '{', '}', '\\']))
            .copied()
            .collect::<Vec<_>>()
            .join("/");
        Ok(Filter {
            glob: Some(m),
            glob_dir,
            after,
        })
    }

    fn accepts_file(&self, path: &str) -> bool {
        let unseen = match &self.after {
            Some((p, line)) => path > p.as_str() || (path == p && *line != u64::MAX),
            None => true,
        };
        unseen && self.glob.as_ref().is_none_or(|g| g.is_match(path))
    }

    /// Lines of `path` an earlier page already covered.
    fn skip_lines(&self, path: &str) -> u64 {
        match &self.after {
            Some((p, line)) if p == path => *line,
            _ => 0,
        }
    }

    /// Whether some file under `dir` could match the glob and come after a
    /// resumed page's position (files are visited in path order, and every
    /// path below `dir` starts with `dir/`).
    fn may_contain(&self, dir: &str) -> bool {
        if let Some((p, _)) = &self.after {
            let prefix = format!("{dir}/");
            if prefix.as_str() < p.as_str() && !p.starts_with(&prefix) {
                return false;
            }
        }
        let lp = self.glob_dir.as_str();
        lp.is_empty()
            || dir == lp
            || dir.strip_prefix(lp).is_some_and(|r| r.starts_with('/'))
            || lp.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// Counts the walk keeps while the pipeline consumes it.
#[derive(Default)]
struct WalkStats {
    considered: AtomicU64,
    dirs_pruned: AtomicU64,
}

/// A child of an opened directory that the walk will visit: a file, or a
/// directory whose filter did not rule it out, with its node already read.
enum Child {
    Dir {
        path: String,
        node: TreeNode,
    },
    /// A directory being opened ahead of the walk.
    Opening {
        path: String,
        task: Opening,
    },
    File(FileRef),
}

/// An opened directory: its children in path order, and how many of its
/// subdirectories their filters ruled out.
struct Opened {
    children: Vec<Child>,
    pruned: u64,
}

/// A directory opened on its own task, which is aborted if the walk is
/// dropped before it gets there (a search that has its matches).
struct Opening(tokio::task::JoinHandle<Result<Opened>>);

impl Drop for Opening {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Directories being opened ahead of the walk at once, per search: a task
/// is started for at most this many of a directory's subdirectories, more as
/// the walk visits them, so a walk has at most this many tasks per level it
/// is in, and at most this many of them open at once. Each open is two
/// batched metadata reads and one batched tree read. What all searches
/// together read from the metadata store at once is bounded separately, by
/// [`Repo::with_search_pool_permits`].
const OPEN_AHEAD: usize = 4;

/// The bytes of subdirectory filters, with the keyframes they need, that
/// opening a directory aims to hold at once. A directory with more reads
/// them in chunks, each judged and dropped as the next arrive (issue 168).
/// It holds at most [`MOST_HELD`], when small filters come before dense ones.
const OPEN_BYTES: usize = 8 << 20;

/// The most subdirectory filters one chunk reads, however small they are.
const OPEN_KEYS: usize = 256;

/// Chunks of filters read at once. Read one after another, a wide directory
/// opened more slowly from Postgres than with one read of them all; two at
/// once do not.
const OPEN_READS: usize = 2;

/// The most one subdirectory's filter can take: a whole row (at most a dense
/// filter), or a patch row and its keyframe. A patch of `p` bytes on a
/// keyframe of `w` has `p * p <= PATCH_BUDGET * w`.
const KEY_BYTES: usize = {
    let whole = 1 + trigram::BLOOM_BITS / 8;
    whole + (trigram::PATCH_BUDGET * whole).isqrt() + 1
};

/// Subdirectory filters in the first chunk, read alone before any size is
/// known: sized for the largest filters there can be, so it stays within
/// [`OPEN_BYTES`] whatever it holds.
const FIRST_CHUNK: usize = OPEN_BYTES / KEY_BYTES;

/// Subdirectory filters in a later chunk, of which [`OPEN_READS`] are read
/// at once: sized for the largest filter the directory has shown so far, so
/// they share [`OPEN_BYTES`], and at most [`OPEN_KEYS`]. Most filters are
/// small, so a directory of many small subdirectories (one per agent, say)
/// is read in a few chunks, not dozens. A chunk of larger filters than any
/// before it holds more than its share: at most [`OPEN_KEYS`] of
/// [`KEY_BYTES`], about 17 MiB, and [`MOST_HELD`] with the other chunk.
fn next_chunk(largest: usize) -> usize {
    (OPEN_BYTES / OPEN_READS / largest.max(1)).clamp(1, OPEN_KEYS)
}

/// The most bytes of filters opening a directory can hold: [`OPEN_READS`]
/// chunks of [`OPEN_KEYS`] of the largest filters, about 35 MiB.
const MOST_HELD: usize = OPEN_READS * OPEN_KEYS * KEY_BYTES;

// The first chunk, read alone, stays within the aim, which is within the
// most a directory can hold.
const _: () = assert!(FIRST_CHUNK * KEY_BYTES <= OPEN_BYTES && OPEN_BYTES <= MOST_HELD);

/// The next `n` of `keys` from `at`, if any are left.
fn take_keys<'a>(keys: &'a [Hash], at: &mut usize, n: usize) -> Option<&'a [Hash]> {
    let start = *at;
    *at = (start + n).min(keys.len());
    (start < *at).then(|| &keys[start..*at])
}

/// What opening a directory needs, shared by the walk and the tasks that
/// open directories ahead of it.
struct Opener {
    repo: Repo,
    /// The revision searched, whose tree every directory opened is in, and
    /// its first parent, whose tree a missing filter is derived after: what
    /// the walk reads under ([`Repo::reading_under`]), made once for every
    /// directory and file.
    scope: Arc<[ChangesetId]>,
    /// The first parent's tree, if this process held it when the search
    /// started: taken from the same read as `scope`.
    pred: Option<index::Pred>,
    filter: Arc<Filter>,
    compiled: Arc<Compiled>,
    indexed: bool,
    counters: Arc<Counters>,
    ahead: Arc<tokio::sync::Semaphore>,
}

impl Opener {
    /// Whether a directory filter admits the query.
    fn admits(&self, f: &StoredFilter) -> Result<bool> {
        self.compiled.admits_tree(&f.row, f.keyframe.as_deref())
    }

    /// The children of the directory `dir` (node `node`) that the walk will
    /// visit, in path order. Reads what they need in batches: the filters of
    /// the subdirectories in chunks ([`next_chunk`]), [`OPEN_READS`] at a
    /// time, the rows of the files in one, then one `read_trees` for the
    /// subdirectories that survive.
    async fn open(&self, dir: &str, node: TreeNode) -> Result<Opened> {
        Repo::reading_under_scope(self.scope.clone(), Box::pin(self.open_in(dir, node))).await
    }

    async fn open_in(&self, dir: &str, node: TreeNode) -> Result<Opened> {
        let mut entries: Vec<(String, TreeEntry)> = node.entries.into_iter().collect();
        entries.sort_by_cached_key(|(name, e)| match e {
            TreeEntry::Dir { .. } => format!("{name}/"),
            TreeEntry::File { .. } => name.clone(),
        });
        let mut dirs: Vec<(usize, String, Hash)> = Vec::new();
        let mut files: Vec<(usize, FileRef)> = Vec::new();
        for (i, (name, entry)) in entries.into_iter().enumerate() {
            let path = join(dir, &name);
            match entry {
                TreeEntry::Dir { tree } => {
                    if self.filter.may_contain(&path) {
                        dirs.push((i, path, tree));
                    }
                }
                TreeEntry::File {
                    content,
                    kind,
                    size,
                } => {
                    if self.filter.accepts_file(&path) {
                        let skip_lines = self.filter.skip_lines(&path);
                        files.push((
                            i,
                            FileRef {
                                path,
                                content,
                                kind,
                                size,
                                row: None,
                                skip_lines,
                            },
                        ));
                    }
                }
            }
        }
        let mut pruned = 0;
        if self.indexed {
            // Taken here, under the caller's `ahead` permit if it holds one,
            // and released before the tree reads: a pool permit never waits
            // on `ahead`, so the two semaphores cannot wait on each other.
            let mut pool = PoolSlot::acquire(self.repo.search_pool.as_deref()).await?;
            // Files that `check_file` skips without a row need none.
            let wanted: Vec<usize> = (0..files.len())
                .filter(|&k| needs_row(&files[k].1))
                .collect();
            let blob_keys: Vec<Hash> = wanted.iter().map(|&k| files[k].1.content).collect();
            let tree_keys: Vec<Hash> = dirs.iter().map(|d| d.2).collect();
            let mut at = 0;
            let mut reads = futures_util::stream::FuturesOrdered::new();
            if let Some(keys) = take_keys(&tree_keys, &mut at, FIRST_CHUNK) {
                reads.push_back(self.repo.search_tree_rows(keys));
            }
            let (first, blob_rows) = futures_util::try_join!(
                async { reads.next().await.transpose() },
                self.repo.stored_blob_rows(&blob_keys, &self.counters),
            )?;
            for (k, row) in wanted.into_iter().zip(blob_rows) {
                files[k].1.row = row;
            }
            let mut kept = Vec::with_capacity(dirs.len());
            let mut left = dirs.into_iter();
            // Chunks whose reads finished early, in order, ahead of `reads`.
            let mut done = VecDeque::new();
            let mut next = first;
            let mut largest = 0;
            while let Some(rows) = next {
                // Each row is dropped once judged, and the next chunks are
                // read only after: at most `OPEN_READS` chunks are held.
                // Rows first: `zip` takes from its first iterator before it
                // finds the second empty.
                for (row, d) in rows.into_iter().zip(left.by_ref()) {
                    let row = match row {
                        Some(row) => row,
                        // A cold filter is derived under the pool permit
                        // (the class limit already bounds how many
                        // searches do this), or waited for without it.
                        // A read in flight moves only while awaited, and
                        // would hold its connection while the derivation
                        // waits for one: it is finished first.
                        None => {
                            while let Some(rows) = reads.next().await {
                                done.push_back(rows?);
                            }
                            self.repo
                                .search_tree_row_missing(d.2, None, &self.counters, &mut pool)
                                .await?
                        }
                    };
                    let bytes = row.row.len() + row.keyframe.as_ref().map_or(0, |k| k.len());
                    largest = largest.max(bytes);
                    if self.admits(&row)? {
                        kept.push(d);
                    } else {
                        pruned += 1;
                    }
                }
                while reads.len() + done.len() < OPEN_READS {
                    let Some(keys) = take_keys(&tree_keys, &mut at, next_chunk(largest)) else {
                        break;
                    };
                    reads.push_back(self.repo.search_tree_rows(keys));
                }
                next = match done.pop_front() {
                    Some(rows) => Some(rows),
                    None => reads.next().await.transpose()?,
                };
            }
            dirs = kept;
        }
        let hashes: Vec<Hash> = dirs.iter().map(|d| d.2).collect();
        let nodes = self.repo.read_trees(&hashes).await?;
        let mut out: Vec<(usize, Child)> = Vec::with_capacity(dirs.len() + files.len());
        out.extend(
            dirs.into_iter()
                .zip(nodes)
                .map(|((i, path, _), node)| (i, Child::Dir { path, node })),
        );
        out.extend(files.into_iter().map(|(i, f)| (i, Child::File(f))));
        out.sort_unstable_by_key(|c| c.0);
        Ok(Opened {
            children: out.into_iter().map(|(_, c)| c).collect(),
            pruned,
        })
    }

    /// Start opening the next subdirectories of `level` on tasks of their
    /// own, until [`OPEN_AHEAD`] of its children are being opened: a task
    /// per subdirectory of a wide directory would hold them all at once.
    /// At most [`OPEN_AHEAD`] run at a time across the walk, in path order.
    fn open_ahead(self: &Arc<Self>, level: &mut Level) {
        while level.opening < OPEN_AHEAD && level.seen < level.children.len() {
            let child = &mut level.children[level.seen];
            level.seen += 1;
            let Child::Dir { path, node } = child else {
                continue;
            };
            let opener = self.clone();
            let dir = path.clone();
            let node = std::mem::take(node);
            // The semaphore is fair, so directories start in walk order.
            let task = tokio::spawn(async move {
                let _permit = opener
                    .ahead
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|e| Error::Other(format!("search walk: {e}")))?;
                opener.open(&dir, node).await
            });
            *child = Child::Opening {
                path: std::mem::take(path),
                task: Opening(task),
            };
            level.opening += 1;
        }
    }
}

/// The children of a directory the walk is in that it has yet to visit.
struct Level {
    children: VecDeque<Child>,
    /// How many of the first `children` `open_ahead` has looked at.
    seen: usize,
    /// How many of `children` are being opened.
    opening: usize,
}

impl Level {
    /// The next child, for the walk to visit.
    fn pop(&mut self) -> Option<Child> {
        let child = self.children.pop_front()?;
        self.seen = self.seen.saturating_sub(1);
        if matches!(child, Child::Opening { .. }) {
            self.opening -= 1;
        }
        Some(child)
    }
}

/// Depth-first walk that yields files lazily, in path order, so a search that
/// has enough matches stops reading directories too. Directories are visited
/// in the order of their full paths (a directory `a` sorts as `a/`, so it
/// follows a sibling file `a.txt`); this is the same order as sorting the
/// file paths as strings. Uses an explicit stack.
///
/// Opening a directory reads its children's index rows and nodes in batches
/// ([`Opener::open`]), and when the walk enters a directory it starts opening
/// that directory's subdirectories ahead of it, a few at a time. Probed one at
/// a time, these reads were sequential round trips per directory and per file,
/// which set the pace of a search over a large tree. What the walk yields, and
/// in what order, does not depend on how far ahead it has read.
///
/// Owns its inputs (cheap clones and `Arc`s) because a stream closure that
/// takes a borrowing state makes the search future fail the `Send` check that
/// axum handlers need.
struct Walk {
    opener: Arc<Opener>,
    stats: Arc<WalkStats>,
    start: Option<(String, Hash)>,
    first_file: Option<FileRef>,
    stack: Vec<Level>,
}

impl Walk {
    /// Make `opened` the directory the walk is in.
    fn descend(&mut self, opened: Opened) {
        let Opened { children, pruned } = opened;
        self.stats.dirs_pruned.fetch_add(pruned, Ordering::Relaxed);
        let mut level = Level {
            children: children.into(),
            seen: 0,
            opening: 0,
        };
        self.opener.open_ahead(&mut level);
        self.stack.push(level);
    }

    async fn next(&mut self) -> Result<Option<FileRef>> {
        let scope = self.opener.scope.clone();
        Repo::reading_under_scope(scope, Box::pin(self.next_in())).await
    }

    async fn next_in(&mut self) -> Result<Option<FileRef>> {
        if let Some(f) = self.first_file.take() {
            return Ok(Some(f));
        }
        if let Some((path, tree)) = self.start.take() {
            let o = &self.opener;
            let admitted = !o.indexed || {
                // The root's filter is a metadata read like `open`'s, so it
                // takes a pool permit too; no `ahead` permit is held here.
                let mut pool = PoolSlot::acquire(o.repo.search_pool.as_deref()).await?;
                let row = match o.repo.search_tree_rows(&[tree]).await?.pop().flatten() {
                    Some(row) => row,
                    None => {
                        let pred = o.repo.search_pred_at(o.pred, &path).await?;
                        o.repo
                            .search_tree_row_missing(tree, pred, &o.counters, &mut pool)
                            .await?
                    }
                };
                o.admits(&row)?
            };
            if admitted {
                let node = o.repo.read_tree(tree).await?;
                let opened = o.open(&path, node).await?;
                self.descend(opened);
            } else {
                self.stats.dirs_pruned.fetch_add(1, Ordering::Relaxed);
            }
        }
        loop {
            let Some(level) = self.stack.last_mut() else {
                return Ok(None);
            };
            let child = level.pop();
            // Start the next before this one is awaited or descended into.
            self.opener.open_ahead(level);
            match child {
                None => {
                    self.stack.pop();
                }
                Some(Child::Dir { path, node }) => {
                    let opened = self.opener.open(&path, node).await?;
                    self.descend(opened);
                }
                Some(Child::Opening { path, mut task }) => {
                    let opened = (&mut task.0).await.map_err(|e| {
                        Error::Other(format!("search walk failed in {path}: {e}"))
                    })??;
                    self.descend(opened);
                }
                Some(Child::File(f)) => {
                    self.stats.considered.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(f));
                }
            }
        }
    }
}

/// The directory or file a search is restricted to, as a repository path:
/// empty and `.` components are dropped, so `src//lib`, `./src` and `/src/`
/// search what they name. `..` is kept: no tree holds an entry of that
/// name, so it finds nothing, as before.
pub(crate) fn normal_search_path(path: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    parts.join("/")
}

/// Whether `check_file` consults the file's index row.
fn needs_row(f: &FileRef) -> bool {
    f.kind != FileKind::Symlink && f.size <= MAX_INDEXED_BYTES
}

impl Repo {
    /// Search the tree of `id`. Matches come ordered by path, then line, so
    /// the same query on the same revision always returns the same answer,
    /// with or without the index.
    pub async fn search(&self, id: ChangesetId, q: &SearchQuery) -> Result<SearchResponse> {
        Ok(self.search_from(id, q, None).await?.0)
    }

    /// Search `rev` (a ref name or full id), one page at a time: `after` is
    /// the `next` cursor of the previous page, which pins the revision the
    /// first page resolved, so later pages search the same tree even if the
    /// ref moved. `Invalid` if `after` is malformed or belongs to another
    /// query.
    pub async fn search_page(
        &self,
        rev: &str,
        q: &SearchQuery,
        after: Option<&str>,
    ) -> Result<SearchResponse> {
        let (id, pos) = self.search_resume(rev, q, after).await?;
        self.search_page_at(rev, id, q, pos.as_ref()).await
    }

    /// The query's fingerprint for search cursors.
    fn search_fingerprint(rev: &str, q: &SearchQuery) -> Fingerprint {
        Fingerprint::of(
            CursorKind::Search,
            &(
                rev,
                q.pattern.as_str(),
                q.regex,
                q.case_insensitive,
                normal_search_path(&q.path),
                q.glob.as_deref(),
            ),
        )
    }

    /// The revision a search page reads (`rev` resolved, or the one an
    /// earlier page's cursor pins) and where in it the page starts.
    pub(crate) async fn search_resume(
        &self,
        rev: &str,
        q: &SearchQuery,
        after: Option<&str>,
    ) -> Result<(ChangesetId, Option<SearchPos>)> {
        let fp = Self::search_fingerprint(rev, q);
        match after {
            None => Ok((self.resolve(rev).await?, None)),
            Some(text) => {
                let pos: SearchPos = cursor::decode(text, CursorKind::Search, fp)?;
                match self.root_tree(pos.id).await {
                    Ok(_) => {}
                    Err(Error::NotFound(_)) => {
                        return Err(Error::Invalid(
                            "bad cursor: it names an unknown changeset".into(),
                        ))
                    }
                    Err(e) => return Err(e),
                }
                Ok((pos.id, Some(pos)))
            }
        }
    }

    /// One page of the search of the tree of `id`, whose cursor pins `id`.
    pub(crate) async fn search_page_at(
        &self,
        rev: &str,
        id: ChangesetId,
        q: &SearchQuery,
        pos: Option<&SearchPos>,
    ) -> Result<SearchResponse> {
        let fp = Self::search_fingerprint(rev, q);
        let (mut resp, resume) = self.search_from(id, q, pos).await?;
        if let Some((path, line)) = resume {
            resp.next = cursor::encode(CursorKind::Search, fp, &SearchPos { id, path, line });
        }
        Ok(resp)
    }

    /// Whether a search with `q` consults the index at all.
    pub(crate) fn search_uses_index(q: &SearchQuery) -> Result<bool> {
        let compiled = Compiled::new(&q.pattern, q.regex, q.case_insensitive)?;
        Ok(q.use_index && !compiled.required.is_true())
    }

    /// [`Repo::search`] after `after`, also returning where the next page
    /// starts when this one stopped early: after the last match it kept, or
    /// after the last file it finished when the scan budget ran out. `None`
    /// when the search ended, or when it could not get past a single file.
    async fn search_from(
        &self,
        id: ChangesetId,
        q: &SearchQuery,
        after: Option<&SearchPos>,
    ) -> Result<(SearchResponse, Option<(String, u64)>)> {
        let _running = self.read_load.enter();
        let started = std::time::Instant::now();
        let compiled = Arc::new(Compiled::new(&q.pattern, q.regex, q.case_insensitive)?);
        let after = after.map(|p| (p.path.clone(), p.line));
        let filter = Arc::new(Filter::new(q.glob.as_deref(), after)?);
        let limit = q.limit.clamp(1, MAX_LIMIT);
        let indexed = q.use_index && !compiled.required.is_true();
        // A bounded search (ADR 0058) computes missing rows in memory.
        let scan = self.bounded.as_ref().and_then(|b| b.search.clone());
        let counters = Arc::new(match &scan {
            Some(scan) => Counters::scanning(scan.clone()),
            None => Counters::default(),
        });
        let walk_stats = Arc::new(WalkStats::default());
        let mut stats = SearchStats {
            indexed,
            ..SearchStats::default()
        };

        // A missing filter is derived after the first parent's tree, so the
        // walk reads that tree too: the scope and the predecessor come from
        // one read of the parent, and every tree read below is inside it.
        let parent = self.search_parent(id).await?;
        let scope = index::pred_scope(id, parent);
        let pred = self.search_pred_cached(parent);
        let walk = async {
            let root = self.root_tree(id).await?;
            let start = normal_search_path(&q.path);
            let start = start.as_str();
            let mut walk = Walk {
                opener: Arc::new(Opener {
                    repo: self.clone(),
                    scope: scope.clone(),
                    pred,
                    filter: filter.clone(),
                    compiled: compiled.clone(),
                    indexed,
                    counters: counters.clone(),
                    ahead: Arc::new(tokio::sync::Semaphore::new(OPEN_AHEAD)),
                }),
                stats: walk_stats.clone(),
                start: None,
                first_file: None,
                stack: Vec::new(),
            };
            match self.entry_at(root, start).await? {
                None => {}
                Some(TreeEntry::Dir { tree }) => walk.start = Some((start.to_string(), tree)),
                Some(TreeEntry::File {
                    content,
                    kind,
                    size,
                }) if filter.accepts_file(start) => {
                    walk_stats.considered.fetch_add(1, Ordering::Relaxed);
                    walk.first_file = Some(FileRef {
                        path: start.to_string(),
                        content,
                        kind,
                        size,
                        row: None,
                        skip_lines: filter.skip_lines(start),
                    });
                }
                Some(TreeEntry::File { .. }) => {}
            }
            // After an error the walk is emptied, so the stream ends.
            let files = stream::unfold(walk, |mut w| async move {
                match w.next().await {
                    Ok(Some(f)) => Some((Ok(f), w)),
                    Ok(None) => None,
                    Err(e) => {
                        (w.start, w.first_file, w.stack) = (None, None, Vec::new());
                        Some((Err(e), w))
                    }
                }
            });
            // Owned items: a closure over `&FileRef` makes the future fail the
            // `Send` check that axum handlers need.
            let outcomes = files
                .map(|f| {
                    let (compiled, counters) = (&compiled, &counters);
                    async move {
                        let f = f?;
                        let path = f.path.clone();
                        let outcome = self
                            .check_file(f, compiled, indexed, limit + 1, counters)
                            .await?;
                        Ok::<_, Error>((path, outcome))
                    }
                })
                .buffered(CONCURRENCY);
            let mut outcomes = std::pin::pin!(outcomes);

            let mut matches: Vec<SearchMatch> = Vec::new();
            let mut truncated = false;
            let mut resume = None;
            // The last file finished, for a page the scan budget cut short.
            let mut done: Option<String> = None;
            while let Some(outcome) = outcomes.next().await {
                let (path, outcome) = outcome?;
                if stats.bytes_scanned + outcome.fetched() > q.max_scan_bytes {
                    truncated = true;
                    resume = done.map(|p| (p, u64::MAX));
                    break;
                }
                stats.bytes_scanned += outcome.fetched();
                match outcome {
                    Outcome::Pruned => stats.files_pruned += 1,
                    Outcome::Skipped { .. } => stats.files_skipped += 1,
                    Outcome::Scanned { matches: m, .. } => {
                        stats.files_scanned += 1;
                        matches.extend(m);
                        if matches.len() > limit {
                            matches.truncate(limit);
                            truncated = true;
                            let last = matches.last().expect("limit is at least 1");
                            resume = Some((last.path.as_str().to_string(), last.line_number));
                            break;
                        }
                    }
                }
                done = Some(path);
            }
            Ok::<_, Error>((matches, truncated, resume))
        };
        // Replaces any outer scope: no caller searches inside another walk.
        let (matches, truncated, resume) =
            Repo::reading_under_scope(scope.clone(), Box::pin(walk)).await?;
        stats.files_considered = walk_stats.considered.load(Ordering::Relaxed);
        stats.dirs_pruned = walk_stats.dirs_pruned.load(Ordering::Relaxed);
        stats.blob_rows_derived = counters.blob_rows();
        stats.tree_rows_derived = counters.tree_rows();
        if let Some(scan) = &scan {
            stats.files_unindexed = scan.files.load(Ordering::Relaxed);
        }
        metrics::counter!("leep_search_total", "indexed" => indexed.to_string()).increment(1);
        metrics::histogram!("leep_search_duration_seconds").record(started.elapsed().as_secs_f64());
        Ok((
            SearchResponse {
                matches,
                truncated,
                stats,
                next: None,
                answered_at: None,
                behind: None,
            },
            resume,
        ))
    }

    /// Compute every missing index row for the tree of `id`, so later
    /// searches pay nothing for it. Idempotent.
    pub async fn derive_search(&self, id: ChangesetId) -> Result<SearchIndexReport> {
        let counters = Counters::default();
        // The parent is read once, for both the scope and the predecessor,
        // and both roots are read inside the scope.
        let parent = self.search_parent(id).await?;
        let derive = async {
            let root = self.root_tree(id).await?;
            let pred = self.search_pred(parent).await?;
            self.tree_row_after(root, pred, &counters).await
        };
        Repo::reading_under(&index::pred_scope(id, parent), Box::pin(derive)).await?;
        Ok(SearchIndexReport {
            blob_rows: counters.blob_rows(),
            tree_rows: counters.tree_rows(),
        })
    }

    /// The predecessor of the directory `path` for a search that must
    /// derive its filter: the directory there in `pred`, the first parent's
    /// tree the search started with. For a search under a path, the nodes
    /// on the way down are read, from the node cache when they are there.
    async fn search_pred_at(
        &self,
        pred: Option<index::Pred>,
        path: &str,
    ) -> Result<Option<index::Pred>> {
        let Some(mut pred) = pred else {
            return Ok(None);
        };
        if path.is_empty() {
            return Ok(Some(pred));
        }
        match self.entry_at(pred.tree, path).await? {
            Some(TreeEntry::Dir { tree }) => {
                pred.tree = tree;
                Ok(Some(pred))
            }
            _ => Ok(None),
        }
    }

    /// Decide one file: skip it, rule it out by its trigram set, or fetch and
    /// match it. At most `max` matches are kept, since no more can be used.
    async fn check_file(
        &self,
        mut f: FileRef,
        compiled: &Arc<Compiled>,
        indexed: bool,
        max: usize,
        counters: &Counters,
    ) -> Result<Outcome> {
        if !needs_row(&f) {
            return Ok(Outcome::Skipped { fetched: 0 });
        }
        if indexed {
            let row = match f.row.take() {
                Some(row) => row,
                None => self.blob_row_stored(f.content, f.size, counters).await?,
            };
            match compiled.admits_stored_blob(&row.row, row.keyframe.as_deref())? {
                None => return Ok(Outcome::Skipped { fetched: 0 }),
                Some(false) => return Ok(Outcome::Pruned),
                Some(true) => {}
            }
        }
        let data = self
            .read_content(&f.content)
            .await?
            .ok_or_else(|| Error::Storage(format!("blob {} missing for {}", f.content, f.path)))?;
        let fetched = data.len() as u64;
        let path = RepoPath::new(f.path.as_str())?;
        let skip_lines = f.skip_lines;
        // Matching is the CPU part of a search; off the async workers, files
        // in flight are matched on as many threads as the runtime allows.
        let compiled = compiled.clone();
        let scanned = tokio::task::spawn_blocking(move || {
            if !is_text(&data) {
                return None;
            }
            let text = std::str::from_utf8(&data).expect("checked by is_text");
            let mut matches = Vec::new();
            compiled.scan_after(&path, text, skip_lines, max, &mut matches);
            Some(matches)
        })
        .await
        .map_err(|e| Error::Other(format!("search scan failed: {e}")))?;
        let Some(matches) = scanned else {
            return Ok(Outcome::Skipped { fetched });
        };
        Ok(Outcome::Scanned { fetched, matches })
    }
}
