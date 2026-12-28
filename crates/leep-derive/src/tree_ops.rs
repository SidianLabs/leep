//! Tree operations: applying changes, lookups, listings and tree diffs.

use std::cmp::Ordering;
use std::collections::{btree_map, BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::{DiffEntry, DiffResponse, FileInfo, FilesResponse, TreeResponse};
use leep_core::rename::{Detected, RenameOptions};
use leep_core::{ChangesetId, Error, FileChange, Hash, RepoPath, Result, TreeEntry, TreeNode};

use crate::cursor::{self, path_cursor, CursorKind, Fingerprint, PathPos};
use crate::Repo;

/// Most tree nodes one [`Repo::read_trees`] of a listing or diff walk asks
/// for, bounding the bytes held at once.
const TREE_BATCH: usize = 1024;

/// Names a listing or a diff compares or returns between yields to the
/// runtime. A page of 10,000 files in directories of 1,000 is about 81,000
/// steps and never yields, so it costs what it did, while a listing or
/// diff without a limit over a large tree gives its worker back about every
/// 20 ms. At 65,536 such pages yielded once each, and 16 of them
/// interleaving on two workers cost a fifth of their pages a second.
const PACE_STEPS: usize = 98_304;

/// Counts a walk's steps and yields to the runtime every [`PACE_STEPS`].
#[derive(Default)]
struct Pace(usize);

impl Pace {
    async fn step(&mut self, n: usize) {
        self.0 += n;
        if self.0 >= PACE_STEPS {
            self.0 = 0;
            tokio::task::yield_now().await;
        }
    }
}

pub(crate) fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

fn depth(dir: &str) -> usize {
    if dir.is_empty() {
        0
    } else {
        dir.matches('/').count() + 1
    }
}

pub(crate) fn file_info(path: RepoPath, e: &TreeEntry) -> Option<FileInfo> {
    match e {
        TreeEntry::File {
            content,
            kind,
            size,
        } => Some(FileInfo {
            path,
            content: *content,
            kind: *kind,
            size: *size,
        }),
        TreeEntry::Dir { .. } => None,
    }
}

/// Where [`build_tree`] reads the nodes it rewrites from.
#[derive(Clone, Copy)]
pub(crate) enum Reads<'a> {
    /// [`Repo::read_tree`]: stored nodes, and nodes of trees created without
    /// them derived on demand (ADR 0069).
    Repo,
    /// A lazy derivation's own reads (ADR 0069): the nodes the chain built
    /// so far, then (if `cached`) nodes derived earlier, then stored nodes,
    /// and never a derivation of their own, so deriving never recurses.
    Derive {
        local: &'a HashMap<Hash, Arc<TreeNode>>,
        cached: bool,
    },
}

impl Reads<'_> {
    async fn read(self, repo: &Repo, tree: Hash) -> Result<Arc<TreeNode>> {
        match self {
            Reads::Repo => repo.read_tree_shared(tree).await,
            Reads::Derive { local, cached } => {
                if let Some(n) = local.get(&tree) {
                    return Ok(n.clone());
                }
                if cached {
                    if let Some(n) = repo.derived_node(&tree) {
                        return Ok(n);
                    }
                }
                match repo.read_tree_stored_opt(tree).await? {
                    Some(n) => Ok(n),
                    None => repo.missing_tree(tree),
                }
            }
        }
    }
}

/// Load the directory nodes along `dir` into `nodes` (which must contain the
/// root). Returns false if a component is absent and `create` is false.
async fn ensure_dir(
    repo: &Repo,
    reads: Reads<'_>,
    nodes: &mut HashMap<String, Arc<TreeNode>>,
    dir: &str,
    create: bool,
) -> Result<bool> {
    let mut cur = String::new();
    for comp in dir.split('/').filter(|c| !c.is_empty()) {
        let next = join(&cur, comp);
        if !nodes.contains_key(&next) {
            let node = match nodes[&cur].entries.get(comp) {
                Some(TreeEntry::Dir { tree }) => reads.read(repo, *tree).await?,
                None if create => Arc::new(TreeNode::default()),
                None => return Ok(false),
                Some(TreeEntry::File { .. }) => {
                    return Err(Error::Invalid(format!("{next} is a file, not a directory")))
                }
            };
            nodes.insert(next.clone(), node);
        }
        cur = next;
    }
    Ok(true)
}

/// A tree [`build_tree`] built in memory: its root hash and the nodes it
/// rewrote, deepest first, so the root comes last.
pub(crate) struct Built {
    pub(crate) root: Hash,
    pub(crate) nodes: Vec<(Hash, Bytes, Arc<TreeNode>)>,
    /// `Modify` changes that set a file to the entry `base` already held
    /// ([`note_noop_modifies`]).
    pub(crate) noop_modifies: u64,
}

/// Count `Modify` changes that set a file to exactly the entry the parent's
/// tree already held. A client may send such a change, so it is not
/// refused; but a parent root naming a later version of the same tree shows
/// as one, so a rise is worth a look. Called only where a client's
/// changeset is created or its root first derived
/// ([`apply_changes_noting`]), so the server's own applies do not count.
pub(crate) fn note_noop_modifies(base: Hash, built: &Built) {
    if built.noop_modifies > 0 {
        metrics::counter!("leep_tree_noop_modifies_total").increment(built.noop_modifies);
        #[cfg(test)]
        NOOP_NOTED.with(|n| n.set(n.get() + built.noop_modifies));
        tracing::debug!(
            %base,
            root = %built.root,
            count = built.noop_modifies,
            "changes set files to the entries the parent tree already holds"
        );
    }
}

#[cfg(test)]
thread_local! {
    /// What [`note_noop_modifies`] counted on this thread: a test's own
    /// count, which the global metric is not while tests run in parallel.
    static NOOP_NOTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The no-op `Modify` changes counted on this thread so far.
#[cfg(test)]
pub(crate) fn noop_modifies_noted() -> u64 {
    NOOP_NOTED.with(|n| n.get())
}

/// Apply `changes` to the tree `base`, rewriting only directories on changed
/// paths and pruning empty ones. Returns the new root hash. Errors with
/// `Invalid` for deletes of absent files and file/directory clashes.
///
/// The nodes written and the contents `changes` names are flushed
/// (`BlobStore::flush_blobs`) before it returns, so the changeset built on the
/// result can be stored at once (ADR 0044). Callers check the contents exist
/// first, so the flush follows whatever write made them visible.
pub(crate) async fn apply_changes(
    repo: &Repo,
    base: Hash,
    changes: &BTreeMap<RepoPath, FileChange>,
) -> Result<Hash> {
    Ok(apply_changes_with(repo, base, changes, false, None)
        .await?
        .0)
}

/// [`apply_changes`], counting no-op `Modify` changes
/// ([`note_noop_modifies`]): for a client's changeset as it is created, or
/// its root as first derived. A server's own applies (gc's computed roots,
/// merges, rebased copies, land retries) would count the same changes
/// again.
pub(crate) async fn apply_changes_noting(
    repo: &Repo,
    base: Hash,
    changes: &BTreeMap<RepoPath, FileChange>,
) -> Result<Hash> {
    Ok(apply_changes_with(repo, base, changes, true, None).await?.0)
}

/// [`apply_changes`], or [`apply_changes_noting`] if `note`, also returning
/// the nodes it wrote: a create forgets them as unstored once the
/// changeset that names them is stored ([`crate::lazy_tree`]). `base` is
/// `parent`'s tree: if it is unstored, the nodes of it the new tree keeps
/// are derived once from `parent`'s nearest stored tree
/// ([`Repo::unstored_below`]).
pub(crate) async fn apply_changes_written(
    repo: &Repo,
    base: Hash,
    changes: &BTreeMap<RepoPath, FileChange>,
    note: bool,
    parent: Option<ChangesetId>,
) -> Result<(Hash, Vec<Hash>)> {
    apply_changes_with(repo, base, changes, note, parent).await
}

async fn apply_changes_with(
    repo: &Repo,
    base: Hash,
    changes: &BTreeMap<RepoPath, FileChange>,
    note: bool,
    parent: Option<ChangesetId>,
) -> Result<(Hash, Vec<Hash>)> {
    let started = std::time::Instant::now();
    let tree = apply_changes_inner(repo, base, changes, note, parent).await;
    if let Some(m) = &repo.node_memo {
        m.add_tree_time(started.elapsed());
    }
    tree
}

async fn apply_changes_inner(
    repo: &Repo,
    base: Hash,
    changes: &BTreeMap<RepoPath, FileChange>,
    note: bool,
    parent: Option<ChangesetId>,
) -> Result<(Hash, Vec<Hash>)> {
    if changes.is_empty() {
        if base == TreeNode::empty_hash() {
            let empty = TreeNode::default();
            repo.put_rescuing_many_loose(vec![(base, Bytes::from(empty.encode()))], &[])
                .await?;
        }
        return Ok((base, Vec::new()));
    }
    let built = build_tree(repo, Reads::Repo, base, changes).await?;
    if note {
        note_noop_modifies(base, &built);
    }
    // Store every rewritten node in one batch (the changeset that will
    // reference them is written after all of them), keeping them decoded
    // for the rest of a land batch attempt. On an unstored base (ADR 0069)
    // the nodes of it the new tree keeps go too, so the tree is whole.
    let below = repo.unstored_below(base, &built, parent).await?;
    let mut rewritten = Vec::with_capacity(below.len() + built.nodes.len());
    for (h, bytes, node) in below.into_iter().chain(built.nodes) {
        if let Some(m) = &repo.node_memo {
            m.insert(h, node);
        }
        rewritten.push((h, bytes));
    }
    let written: Vec<Hash> = rewritten.iter().map(|(h, _)| *h).collect();
    repo.put_rescuing_many_loose(rewritten, &named_contents(changes))
        .await?;
    Ok((built.root, written))
}

/// The distinct contents `changes` names, sorted.
pub(crate) fn named_contents(changes: &BTreeMap<RepoPath, FileChange>) -> Vec<Hash> {
    let mut named: Vec<Hash> = changes
        .values()
        .filter_map(|c| match c {
            FileChange::Modify { content, .. } => Some(*content),
            FileChange::Delete => None,
        })
        .collect();
    named.sort_unstable();
    named.dedup();
    named
}

/// The tree of `changes` applied to `base`, built in memory and stored
/// nowhere: what [`apply_changes`] stores, with the same checks and errors.
/// Reads the nodes it rewrites through `reads`.
pub(crate) async fn build_tree(
    repo: &Repo,
    reads: Reads<'_>,
    base: Hash,
    changes: &BTreeMap<RepoPath, FileChange>,
) -> Result<Built> {
    if changes.is_empty() {
        return Ok(Built {
            root: base,
            nodes: Vec::new(),
            noop_modifies: 0,
        });
    }
    // Shared with the caches until changed: only the directories on the
    // changed paths are copied, by `Arc::make_mut`, once each.
    let mut nodes: HashMap<String, Arc<TreeNode>> = HashMap::new();
    nodes.insert(String::new(), reads.read(repo, base).await?);

    // Deletes first, so a changeset may replace a file with a directory.
    let mut deleted = false;
    for (path, change) in changes {
        if !matches!(change, FileChange::Delete) {
            continue;
        }
        let absent = || Error::Invalid(format!("delete of absent path {path}"));
        let dir = parent_dir(path.as_str());
        if !ensure_dir(repo, reads, &mut nodes, dir, false).await? {
            return Err(absent());
        }
        let node = nodes.get_mut(dir).expect("loaded");
        match node.entries.get(path.file_name()) {
            Some(TreeEntry::File { .. }) => Arc::make_mut(node).entries.remove(path.file_name()),
            _ => return Err(absent()),
        };
        deleted = true;
    }
    if deleted {
        prune(&mut nodes);
    }
    let mut noop_modifies = 0;
    for (path, change) in changes {
        let FileChange::Modify {
            content,
            kind,
            size,
        } = change
        else {
            continue;
        };
        let dir = parent_dir(path.as_str());
        ensure_dir(repo, reads, &mut nodes, dir, true).await?;
        let node = nodes.get_mut(dir).expect("loaded");
        let entry = TreeEntry::File {
            content: *content,
            kind: *kind,
            size: *size,
        };
        match node.entries.get(path.file_name()) {
            Some(TreeEntry::Dir { .. }) => {
                return Err(Error::Invalid(format!("{path} is a directory")))
            }
            Some(held) if *held == entry => noop_modifies += 1,
            _ => {}
        }
        Arc::make_mut(node)
            .entries
            .insert(path.file_name().to_string(), entry);
    }

    // Rebuild bottom-up.
    let mut dirs: Vec<String> = nodes.keys().filter(|d| !d.is_empty()).cloned().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(depth(d)));
    let mut rewritten = Vec::with_capacity(dirs.len() + 1);
    for d in dirs {
        let node = nodes.remove(&d).expect("present");
        let parent = Arc::make_mut(nodes.get_mut(parent_dir(&d)).expect("parent loaded"));
        let name = d.rsplit('/').next().expect("non-empty");
        if node.entries.is_empty() {
            parent.entries.remove(name);
        } else {
            let h = encode_node(node, &mut rewritten);
            parent
                .entries
                .insert(name.to_string(), TreeEntry::Dir { tree: h });
        }
    }
    let root = nodes.remove("").expect("root");
    let root = encode_node(root, &mut rewritten);
    Ok(Built {
        root,
        nodes: rewritten,
        noop_modifies,
    })
}

/// Encode `node` once for its hash and its bytes, and queue it.
fn encode_node(node: Arc<TreeNode>, rewritten: &mut Vec<(Hash, Bytes, Arc<TreeNode>)>) -> Hash {
    let bytes = node.encode();
    let h = Hash::of_object(TreeNode::KIND, &bytes);
    rewritten.push((h, Bytes::from(bytes), node));
    h
}

/// Drop loaded directories that became empty (deepest first).
fn prune(nodes: &mut HashMap<String, Arc<TreeNode>>) {
    let mut dirs: Vec<String> = nodes.keys().filter(|d| !d.is_empty()).cloned().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(depth(d)));
    for d in dirs {
        if nodes[&d].entries.is_empty() {
            nodes.remove(&d);
            let name = d.rsplit('/').next().expect("non-empty");
            if let Some(p) = nodes.get_mut(parent_dir(&d)) {
                Arc::make_mut(p).entries.remove(name);
            }
        }
    }
}

impl Repo {
    /// Entry at `path` under `tree`; `""` is the root directory itself.
    pub(crate) async fn entry_at(&self, tree: Hash, path: &str) -> Result<Option<TreeEntry>> {
        let mut cur = TreeEntry::Dir { tree };
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let TreeEntry::Dir { tree } = cur else {
                return Ok(None);
            };
            // Borrowed from the shared node: a wide directory is not copied
            // to take one entry.
            match self.read_tree_shared(tree).await?.entries.get(comp) {
                Some(e) => cur = e.clone(),
                None => return Ok(None),
            }
        }
        Ok(Some(cur))
    }

    pub(crate) async fn file_at(&self, tree: Hash, path: &RepoPath) -> Result<Option<FileInfo>> {
        Ok(self
            .entry_at(tree, path.as_str())
            .await?
            .and_then(|e| file_info(path.clone(), &e)))
    }

    /// The file at each of `paths` under `tree` (`None` for a directory or
    /// nothing), reading the directories on the way one level at a time with
    /// [`Repo::read_trees`], each node once. What a merge needs of one side
    /// at the paths the other side touched, without walking the rest.
    pub(crate) async fn files_at(
        &self,
        tree: Hash,
        paths: &[&RepoPath],
    ) -> Result<HashMap<RepoPath, Option<FileInfo>>> {
        let names: Vec<&str> = paths.iter().map(|p| p.as_str()).collect();
        let entries = self.entries_at(tree, &names).await?;
        Ok(paths
            .iter()
            .map(|&p| {
                let e = entries.get(p.as_str()).and_then(|e| e.as_ref());
                (p.clone(), e.and_then(|e| file_info(p.clone(), e)))
            })
            .collect())
    }

    /// The entry at each of `paths` (non-empty, `/`-separated) under `tree`,
    /// read as [`Repo::files_at`] reads them.
    pub(crate) async fn entries_at(
        &self,
        tree: Hash,
        paths: &[&str],
    ) -> Result<HashMap<String, Option<TreeEntry>>> {
        // The directories each level needs, by path; level 0 is the root.
        let mut levels: Vec<BTreeSet<&str>> = vec![BTreeSet::from([""])];
        for &s in paths {
            for (i, _) in s.match_indices('/') {
                let d = &s[..i];
                let level = depth(d);
                if levels.len() <= level {
                    levels.resize_with(level + 1, BTreeSet::new);
                }
                levels[level].insert(d);
            }
        }
        // Directory path -> its node's hash, `None` when absent or a file.
        let mut dirs: HashMap<&str, Option<Hash>> = HashMap::from([("", Some(tree))]);
        let mut nodes: HashMap<&str, Arc<TreeNode>> = HashMap::new();
        for level in &levels {
            for &d in level {
                if dirs.contains_key(d) {
                    continue;
                }
                let (parent, name) = d.rsplit_once('/').unwrap_or(("", d));
                let h = match nodes.get(parent).and_then(|n| n.entries.get(name)) {
                    Some(TreeEntry::Dir { tree }) => Some(*tree),
                    _ => None,
                };
                dirs.insert(d, h);
            }
            let read: Vec<(&str, Hash)> = level
                .iter()
                .filter_map(|&d| dirs.get(d).copied().flatten().map(|h| (d, h)))
                .collect();
            let hashes: Vec<Hash> = read.iter().map(|(_, h)| *h).collect();
            for ((d, _), node) in read.into_iter().zip(self.read_trees_shared(&hashes).await?) {
                nodes.insert(d, node);
            }
        }
        let mut out = HashMap::with_capacity(paths.len());
        for &p in paths {
            let (parent, name) = p.rsplit_once('/').unwrap_or(("", p));
            let entry = nodes.get(parent).and_then(|n| n.entries.get(name));
            out.insert(p.to_string(), entry.cloned());
        }
        Ok(out)
    }

    /// One directory level; `NotFound` if `dir` is not a directory.
    pub async fn list_dir(&self, id: ChangesetId, dir: &str) -> Result<TreeResponse> {
        Repo::under(&[id], Box::pin(self.list_dir_in(id, dir))).await
    }

    async fn list_dir_in(&self, id: ChangesetId, dir: &str) -> Result<TreeResponse> {
        let dir = dir.trim_matches('/');
        let root = self.root_tree(id).await?;
        match self.entry_at(root, dir).await? {
            Some(TreeEntry::Dir { tree }) => Ok(TreeResponse {
                path: dir.to_string(),
                tree,
                entries: self.read_tree(tree).await?.entries,
            }),
            _ => Err(Error::NotFound(format!("directory {dir:?}"))),
        }
    }

    /// Recursive file listing under `prefix`, sorted by path.
    pub async fn list_files(&self, id: ChangesetId, prefix: &str) -> Result<Vec<FileInfo>> {
        self.files_after(id, prefix, None, usize::MAX).await
    }

    /// One page of [`Repo::list_files`]: at most `limit` files after the
    /// `after` cursor, with `next` when more remain. `limit: None` is the
    /// whole rest of the listing; `Some(0)` is `Invalid`.
    pub async fn list_files_page(
        &self,
        id: ChangesetId,
        prefix: &str,
        limit: Option<usize>,
        after: Option<&str>,
    ) -> Result<FilesResponse> {
        let fp = Fingerprint::of(CursorKind::Files, &(id, prefix.trim_matches('/')));
        let after = page_start(limit, after, CursorKind::Files, fp)?;
        // One more than the page, to tell a full last page from a middle one.
        let want = limit.map_or(usize::MAX, |l| l.saturating_add(1));
        let mut files = self.files_after(id, prefix, after.as_deref(), want).await?;
        let next = match limit {
            Some(l) if files.len() > l => {
                files.truncate(l);
                Some(path_cursor(
                    CursorKind::Files,
                    fp,
                    files[l - 1].path.as_str(),
                )?)
            }
            _ => None,
        };
        Ok(FilesResponse { files, next })
    }

    /// Up to `want` files under `prefix` whose paths sort after `after`, in
    /// path order. The walk keeps the pending files and unread directories
    /// ordered by [`dir_key`], so it yields in order without collecting the
    /// whole tree and stops once it has `want`. A whole listing reads up to
    /// [`TREE_BATCH`] directories per [`Repo::read_trees`], so a cold one
    /// waits on the store about once per level of depth, as a breadth-first
    /// walk would; a page reads about the directories its files are in
    /// ([`PathQueue::batch_size`]) and builds only the files it returns.
    /// Directories that hold only paths at or before `after` are never
    /// read.
    async fn files_after(
        &self,
        id: ChangesetId,
        prefix: &str,
        after: Option<&str>,
        want: usize,
    ) -> Result<Vec<FileInfo>> {
        Repo::reading_under(
            &[id],
            Box::pin(self.files_after_in(id, prefix, after, want)),
        )
        .await
    }

    async fn files_after_in(
        &self,
        id: ChangesetId,
        prefix: &str,
        after: Option<&str>,
        want: usize,
    ) -> Result<Vec<FileInfo>> {
        let prefix = prefix.trim_matches('/');
        let root = self.root_tree(id).await?;
        let mut q: PathQueue<FileInfo, Hash, Arc<TreeNode>> = PathQueue::new(after);
        let add = |q: &mut PathQueue<FileInfo, Hash, Arc<TreeNode>>,
                   path: String,
                   e: TreeEntry|
         -> Result<()> {
            match e {
                TreeEntry::Dir { tree } => q.dir(path, tree),
                f => {
                    if q.wants(&path) {
                        if let Some(i) = file_info(RepoPath::new(path.clone())?, &f) {
                            q.put(path, i);
                        }
                    }
                }
            }
            Ok(())
        };
        if let Some(e) = self.entry_at(root, prefix).await? {
            add(&mut q, prefix.to_string(), e)?;
        }
        let whole = want == usize::MAX;
        let mut out = Vec::new();
        let mut pace = Pace::default();
        while out.len() < want {
            match q.next() {
                Next::Done => break,
                Next::Ready(f) => {
                    out.push(f);
                    pace.step(1).await;
                }
                Next::File(path, skip, node) => {
                    let name = &path[skip..];
                    let entry = node.entries.get(name).cloned();
                    let (next, seen) = next_file(&node, Bound::Excluded(name));
                    if let Some(next) = next {
                        let key = format!("{}{next}", &path[..skip]);
                        q.open.insert(key, (skip, node.clone()));
                    }
                    if let Some(e) = entry {
                        add(&mut q, path, e)?;
                    }
                    pace.step(1 + seen).await;
                }
                Next::Read => {
                    let n = q.batch_size(want - out.len(), TREE_BATCH, whole);
                    let batch = q.take_dirs(n);
                    let hashes: Vec<Hash> = batch.iter().map(|(_, t)| *t).collect();
                    let nodes = self.read_trees_shared(&hashes).await?;
                    for ((p, _), node) in batch.into_iter().zip(nodes) {
                        // Directories go into the queue now, so the next read
                        // can batch them; files wait behind a cursor until
                        // the walk reaches them.
                        let at = q.after_in(&p);
                        let from = at.as_deref().map_or(Bound::Unbounded, Bound::Included);
                        let mut seen = 0;
                        for (name, child) in node.entries.range::<str, _>((from, Bound::Unbounded))
                        {
                            seen += 1;
                            if matches!(child, TreeEntry::Dir { .. }) {
                                add(&mut q, join(&p, name), child.clone())?;
                            }
                        }
                        if let Some(c) = &at {
                            for name in prefixes_after(c) {
                                if let Some(child @ TreeEntry::Dir { .. }) = node.entries.get(name)
                                {
                                    add(&mut q, join(&p, name), child.clone())?;
                                }
                            }
                        }
                        q.saw(&p, node.entries.len());
                        let (first, scanned) = next_file(&node, from);
                        if let Some(first) = first {
                            let skip = if p.is_empty() { 0 } else { p.len() + 1 };
                            q.open.insert(join(&p, first), (skip, node.clone()));
                        }
                        pace.step(seen + scanned).await;
                    }
                }
            }
        }
        Ok(out)
    }

    /// The entry at `path` (`""` is the root) of `id`'s tree, read under
    /// `id` (ADR 0069).
    pub(crate) async fn entry_of(&self, id: ChangesetId, path: &str) -> Result<Option<TreeEntry>> {
        Repo::under(
            &[id],
            Box::pin(async {
                let root = self.root_tree(id).await?;
                self.entry_at(root, path).await
            }),
        )
        .await
    }

    pub async fn lookup_file(&self, id: ChangesetId, path: &RepoPath) -> Result<Option<FileInfo>> {
        Repo::under(
            &[id],
            Box::pin(async {
                let root = self.root_tree(id).await?;
                self.file_at(root, path).await
            }),
        )
        .await
    }

    pub async fn read_file(
        &self,
        id: ChangesetId,
        path: &RepoPath,
    ) -> Result<Option<(FileInfo, Bytes)>> {
        let Some(info) = self.lookup_file(id, path).await? else {
            return Ok(None);
        };
        let data = self
            .read_content(&info.content)
            .await?
            .ok_or_else(|| Error::Storage(format!("blob {} missing for {path}", info.content)))?;
        Ok(Some((info, data)))
    }

    /// File-level diff of two trees under `prefix`, skipping equal subtrees.
    /// Sorted by path.
    pub(crate) async fn diff_trees(
        &self,
        from: Hash,
        to: Hash,
        prefix: &str,
    ) -> Result<Vec<DiffEntry>> {
        self.diff_trees_after(from, to, prefix, None, usize::MAX)
            .await
    }

    /// Up to `want` entries of [`Repo::diff_trees`] whose paths sort after
    /// `after`, walked in path order like [`Repo::files_after`] so it stops
    /// once it has them. A whole diff reads up to `TREE_BATCH / 2`
    /// directory pairs at once, so a cold one waits on the store about once
    /// per level of depth rather than once per changed directory; a page
    /// reads about the pairs its entries are in.
    async fn diff_trees_after(
        &self,
        from: Hash,
        to: Hash,
        prefix: &str,
        after: Option<&str>,
        want: usize,
    ) -> Result<Vec<DiffEntry>> {
        type Pair = (Option<Hash>, Option<Hash>);
        type Nodes = (Arc<TreeNode>, Arc<TreeNode>);
        let prefix = prefix.trim_matches('/');
        let mut q: PathQueue<DiffEntry, Pair, Nodes> = PathQueue::new(after);
        let is_file = |e: &Option<TreeEntry>| matches!(e, Some(TreeEntry::File { .. }));
        let add = |q: &mut PathQueue<DiffEntry, Pair, Nodes>,
                   path: String,
                   old: Option<TreeEntry>,
                   new: Option<TreeEntry>|
         -> Result<()> {
            if old == new {
                return Ok(());
            }
            let (old_dir, new_dir) = (dir_of(old.as_ref()), dir_of(new.as_ref()));
            // A file opposite a directory (or nothing) is a one-sided file
            // change, and the directory is walked too.
            if (is_file(&old) || is_file(&new) || (old_dir.is_none() && new_dir.is_none()))
                && q.wants(&path)
            {
                let rp = RepoPath::new(path.clone())?;
                let entry = DiffEntry {
                    old: old.as_ref().and_then(|e| file_info(rp.clone(), e)),
                    new: new.as_ref().and_then(|e| file_info(rp.clone(), e)),
                    path: rp,
                };
                q.put(path.clone(), entry);
            }
            if old_dir.is_some() || new_dir.is_some() {
                q.dir(path, (old_dir, new_dir));
            }
            Ok(())
        };
        add(
            &mut q,
            prefix.to_string(),
            self.entry_at(from, prefix).await?,
            self.entry_at(to, prefix).await?,
        )?;
        let whole = want == usize::MAX;
        let mut out = Vec::new();
        let mut pace = Pace::default();
        while out.len() < want {
            match q.next() {
                Next::Done => break,
                Next::Ready(e) => {
                    out.push(e);
                    pace.step(1).await;
                }
                Next::File(path, skip, (a, b)) => {
                    let name = &path[skip..];
                    let (old, new) = (a.entries.get(name).cloned(), b.entries.get(name).cloned());
                    let (next, seen) = next_changed_file(&a, &b, Bound::Excluded(name));
                    if let Some(next) = next {
                        let key = format!("{}{next}", &path[..skip]);
                        q.open.insert(key, (skip, (a.clone(), b.clone())));
                    }
                    add(&mut q, path, old, new)?;
                    pace.step(1 + seen).await;
                }
                Next::Read => {
                    let n = q.batch_size(want - out.len(), TREE_BATCH / 2, whole);
                    let batch = q.take_dirs(n);
                    let hashes: Vec<Hash> = batch
                        .iter()
                        .flat_map(|(_, (a, b))| [*a, *b])
                        .flatten()
                        .collect();
                    // The same node can be on both sides of different pairs.
                    let nodes: HashMap<Hash, Arc<TreeNode>> = hashes
                        .iter()
                        .copied()
                        .zip(self.read_trees_shared(&hashes).await?)
                        .collect();
                    let empty = Arc::new(TreeNode::default());
                    let take = |t: Option<Hash>| match t.and_then(|t| nodes.get(&t)) {
                        Some(n) => n.clone(),
                        None => empty.clone(),
                    };
                    for (path, (old_dir, new_dir)) in batch {
                        let (a, b) = (take(old_dir), take(new_dir));
                        // As in the listing: directories now, files behind
                        // a cursor.
                        let at = q.after_in(&path);
                        let from = at.as_deref().map_or(Bound::Unbounded, Bound::Included);
                        let mut changed = 0;
                        let mut names = Changed::new(&a, &b, from);
                        for (name, old, new) in names.by_ref() {
                            changed += 1;
                            if dir_of(old).is_some() || dir_of(new).is_some() {
                                add(&mut q, join(&path, name), old.cloned(), new.cloned())?;
                            }
                        }
                        let mut seen = names.seen;
                        if let Some(c) = &at {
                            for name in prefixes_after(c) {
                                let (old, new) = (a.entries.get(name), b.entries.get(name));
                                if old != new && (dir_of(old).is_some() || dir_of(new).is_some()) {
                                    add(&mut q, join(&path, name), old.cloned(), new.cloned())?;
                                }
                            }
                            // Counted whole, as for the directories after it.
                            let mut all = Changed::new(&a, &b, Bound::Unbounded);
                            changed = all.by_ref().count();
                            seen += all.seen;
                        }
                        q.saw(&path, changed);
                        let (first, scanned) = next_changed_file(&a, &b, from);
                        if let Some(first) = first {
                            let skip = if path.is_empty() { 0 } else { path.len() + 1 };
                            q.open
                                .insert(join(&path, first), (skip, (a.clone(), b.clone())));
                        }
                        pace.step(seen + scanned).await;
                    }
                }
            }
        }
        Ok(out)
    }

    /// Diff `from` (`None` = empty tree) to `to`, restricted to `prefix`.
    pub async fn diff(
        &self,
        from: Option<ChangesetId>,
        to: ChangesetId,
        prefix: &str,
    ) -> Result<Vec<DiffEntry>> {
        let from_tree = match from {
            Some(f) => self.root_tree(f).await?,
            None => TreeNode::empty_hash(),
        };
        let to_tree = self.root_tree(to).await?;
        let holders: Vec<ChangesetId> = from.into_iter().chain([to]).collect();
        Repo::reading_under(
            &holders,
            Box::pin(self.diff_trees(from_tree, to_tree, prefix)),
        )
        .await
    }

    /// One page of [`Repo::diff`], with renames detected when `renames` is
    /// set: at most `limit` entries after the `after` cursor, with `next`
    /// when more remain. `limit: None` is the whole rest of the diff;
    /// `Some(0)` is `Invalid`.
    ///
    /// Without renames the walk stops after the page. With them, pairing
    /// needs every deleted and added file, so each page walks the whole diff
    /// and detects over all of it (pairs never depend on page size), then
    /// keeps the renames whose `to` is on the page.
    pub async fn diff_page(
        &self,
        from: Option<ChangesetId>,
        to: ChangesetId,
        prefix: &str,
        renames: Option<&RenameOptions>,
        limit: Option<usize>,
        after: Option<&str>,
    ) -> Result<DiffResponse> {
        let prefix = prefix.trim_matches('/');
        let fp = Fingerprint::of(
            CursorKind::Diff,
            &(from, to, prefix, renames.map(|o| o.threshold)),
        );
        let after = page_start(limit, after, CursorKind::Diff, fp)?;
        let from_tree = match from {
            Some(f) => self.root_tree(f).await?,
            None => TreeNode::empty_hash(),
        };
        let to_tree = self.root_tree(to).await?;
        let want = limit.map_or(usize::MAX, |l| l.saturating_add(1));
        let holders: Vec<ChangesetId> = from.into_iter().chain([to]).collect();
        let walk = async {
            let r = match renames {
                None => {
                    let page = self
                        .diff_trees_after(from_tree, to_tree, prefix, after.as_deref(), want)
                        .await?;
                    (page, Detected::default())
                }
                Some(opts) => {
                    let all = self.diff_trees(from_tree, to_tree, prefix).await?;
                    let page: Vec<DiffEntry> = all
                        .iter()
                        .filter(|e| after.as_deref().is_none_or(|a| e.path.as_str() > a))
                        .take(want)
                        .cloned()
                        .collect();
                    // A page past the end has no renames to keep.
                    let found = if page.is_empty() {
                        Detected::default()
                    } else {
                        self.detect_renames(&all, opts).await?
                    };
                    (page, found)
                }
            };
            Ok::<_, Error>(r)
        };
        let (mut entries, found) = Repo::reading_under(&holders, Box::pin(walk)).await?;
        let next = match limit {
            Some(l) if entries.len() > l => {
                entries.truncate(l);
                Some(path_cursor(
                    CursorKind::Diff,
                    fp,
                    entries[l - 1].path.as_str(),
                )?)
            }
            _ => None,
        };
        let on_page: BTreeSet<&RepoPath> = entries.iter().map(|e| &e.path).collect();
        let renames = found
            .renames
            .into_iter()
            .filter(|r| on_page.contains(&r.to))
            .collect();
        Ok(DiffResponse {
            renames,
            renames_truncated: found.truncated,
            entries,
            next,
        })
    }
}

/// Where a page of a path-ordered listing starts: `after`'s path, or the
/// start. A `limit` of 0 would page forever, so it is `Invalid`.
fn page_start(
    limit: Option<usize>,
    after: Option<&str>,
    kind: CursorKind,
    fp: Fingerprint,
) -> Result<Option<String>> {
    if limit == Some(0) {
        return Err(Error::Invalid("limit must be at least 1".into()));
    }
    Ok(after
        .map(|t| cursor::decode::<PathPos>(t, kind, fp))
        .transpose()?
        .map(|p| p.path))
}

/// Where a directory sorts among paths: its path and `/`, so it sorts with
/// its descendants. A name never contains `/`, so between two children of
/// one directory, everything under the smaller key sorts before everything
/// under the larger (`a.txt` < `a/b`, as `.` < `/`). The walk's root is `""`
/// and sorts first.
fn dir_key(path: &str) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    }
}

/// Whether the directory with key `key` holds any path after `after`: its
/// paths all start with `key`, so only when `after` sorts before `key` or
/// lies inside it.
fn dir_follows(key: &str, after: Option<&str>) -> bool {
    after.is_none_or(|a| a < key || a.starts_with(key))
}

/// The pending work of a walk that yields in path order: items ready to
/// yield, keyed by path; directories not yet read, keyed by [`dir_key`];
/// and directories read whose files the walk has not reached, keyed by the
/// path of the next such file. Whatever is smallest across the three comes
/// next, so the walk never sorts at the end and stops as soon as it has
/// enough: a page builds the entries it returns, not those of every
/// directory it read. Items and directories that hold nothing after
/// `after` are dropped on insert.
struct PathQueue<T, D, N> {
    ready: BTreeMap<String, T>,
    dirs: BTreeMap<String, (String, D)>,
    /// Each with the length of its directory's path and `/` (0 at the
    /// root), so the key's tail is the file's name.
    open: BTreeMap<String, (usize, N)>,
    after: Option<String>,
    /// Per depth, the directories read and their children that the walk
    /// visits (all of them, also before `after`), to size the next read
    /// ([`PathQueue::batch_size`]).
    seen: Vec<(usize, usize)>,
}

enum Next<T, N> {
    Ready(T),
    /// The next item is under an unread directory.
    Read,
    /// The next item is the file at this path, in a read directory.
    File(String, usize, N),
    Done,
}

impl<T, D, N> PathQueue<T, D, N> {
    fn new(after: Option<&str>) -> Self {
        PathQueue {
            ready: BTreeMap::new(),
            dirs: BTreeMap::new(),
            open: BTreeMap::new(),
            after: after.map(str::to_string),
            seen: Vec::new(),
        }
    }

    /// Whether an item at `path` belongs in the walk.
    fn wants(&self, path: &str) -> bool {
        self.after.as_deref().is_none_or(|a| path > a)
    }

    fn dir(&mut self, path: String, d: D) {
        let key = dir_key(&path);
        if dir_follows(&key, self.after.as_deref()) {
            self.dirs.insert(key, (path, d));
        }
    }

    fn put(&mut self, path: String, item: T) {
        #[cfg(test)]
        walk_tests::BUILT.with(|b| b.set(b.get() + 1));
        self.ready.insert(path, item);
    }

    /// When `after` lies inside the directory at `path`, the name in it
    /// that `after` is or lies under. No file named before it comes after
    /// `after`, and no directory either unless [`prefixes_after`] names it.
    fn after_in(&self, path: &str) -> Option<String> {
        let a = self.after.as_deref()?;
        let rest = if path.is_empty() {
            a
        } else {
            a.strip_prefix(path)?.strip_prefix('/')?
        };
        Some(rest.split('/').next().unwrap_or(rest).to_string())
    }

    /// Count a directory read, with the `children` of it the walk visits.
    fn saw(&mut self, path: &str, children: usize) {
        let d = depth(path);
        if self.seen.len() <= d {
            self.seen.resize(d + 1, (0, 0));
        }
        self.seen[d].0 += 1;
        self.seen[d].1 += children;
    }

    fn next(&mut self) -> Next<T, N> {
        let r = self.ready.first_key_value().map(|(k, _)| k);
        let d = self.dirs.first_key_value().map(|(k, _)| k);
        let o = self.open.first_key_value().map(|(k, _)| k);
        // A directory goes first only when it sorts strictly first; a
        // ready item and an open file never share a path.
        let read = d.is_some_and(|d| r.is_none_or(|r| d < r) && o.is_none_or(|o| d < o));
        if read {
            return Next::Read;
        }
        match (r, o) {
            (None, None) => Next::Done,
            (Some(r), Some(o)) if o < r => self.pop_open(),
            (None, Some(_)) => self.pop_open(),
            _ => self
                .ready
                .pop_first()
                .map_or(Next::Done, |(_, item)| Next::Ready(item)),
        }
    }

    fn pop_open(&mut self) -> Next<T, N> {
        self.open
            .pop_first()
            .map_or(Next::Done, |(path, (skip, n))| Next::File(path, skip, n))
    }

    /// How many directories the next read takes. A whole walk takes as
    /// many as it may, as before. A page takes, in path order, the
    /// directories it expects to need for the `remaining` items, counting
    /// for each the children per directory seen at its depth, or at the
    /// nearest depth above it not seen yet (at least one, as every
    /// directory holds a file or a change): about the page's nodes, in
    /// about the round trips a whole walk takes. It never takes more than
    /// the old bound, `remaining` up to `cap`, since each directory yields
    /// at least one item.
    fn batch_size(&self, remaining: usize, cap: usize, whole: bool) -> usize {
        let most = remaining.min(cap).max(1);
        if whole {
            return most;
        }
        let per_dir = |d: usize| {
            self.seen[..(d + 1).min(self.seen.len())]
                .iter()
                .rev()
                .find(|s| s.0 > 0)
                .map_or(1, |&(dirs, children)| children.div_ceil(dirs).max(1))
        };
        let (mut n, mut expected) = (0, 0usize);
        for (path, _) in self.dirs.values() {
            if n == most || expected >= remaining {
                break;
            }
            expected = expected.saturating_add(per_dir(depth(path)));
            n += 1;
        }
        n.max(1)
    }

    /// The `n` smallest unread directories, as `(path, payload)`. Reading
    /// them in one batch is always safe: their children sort after them.
    fn take_dirs(&mut self, n: usize) -> Vec<(String, D)> {
        std::iter::from_fn(|| self.dirs.pop_first())
            .take(n.max(1))
            .map(|(_, d)| d)
            .collect()
    }
}

fn dir_of(e: Option<&TreeEntry>) -> Option<Hash> {
    match e {
        Some(TreeEntry::Dir { tree }) => Some(*tree),
        _ => None,
    }
}

/// The names in a directory that are a proper prefix of `name` followed by
/// a character that sorts before `/`: as directories they sort after a
/// path under `name` (`a/` after `a-b/c`), though their names sort before.
fn prefixes_after(name: &str) -> impl Iterator<Item = &str> {
    let b = name.as_bytes();
    (1..b.len())
        .filter(move |&i| b[i] < b'/')
        .map(move |i| &name[..i])
}

/// The first name from `from` on in `node` that is not a directory, and
/// how many names it looked at, for [`Pace`].
fn next_file<'a>(node: &'a TreeNode, from: Bound<&str>) -> (Option<&'a str>, usize) {
    let mut seen = 0;
    let first = node
        .entries
        .range::<str, _>((from, Bound::Unbounded))
        .inspect(|_| seen += 1)
        .find(|(_, e)| !matches!(e, TreeEntry::Dir { .. }))
        .map(|(n, _)| n.as_str());
    (first, seen)
}

/// The first name from `from` on whose entries differ between `a` and `b`
/// and are neither of them a directory, and how many names it looked at.
fn next_changed_file<'a>(
    a: &'a TreeNode,
    b: &'a TreeNode,
    from: Bound<&str>,
) -> (Option<&'a str>, usize) {
    let mut names = Changed::new(a, b, from);
    let first = names
        .by_ref()
        .find(|(_, old, new)| dir_of(*old).is_none() && dir_of(*new).is_none())
        .map(|(n, _, _)| n);
    (first, names.seen)
}

/// The names from a bound on whose entries differ between two nodes, in
/// name order, with both entries.
struct Changed<'a> {
    a: std::iter::Peekable<btree_map::Range<'a, String, TreeEntry>>,
    b: std::iter::Peekable<btree_map::Range<'a, String, TreeEntry>>,
    /// Names compared so far, equal ones included, for [`Pace`].
    seen: usize,
}

type ChangedName<'a> = (&'a str, Option<&'a TreeEntry>, Option<&'a TreeEntry>);

impl<'a> Changed<'a> {
    fn new(a: &'a TreeNode, b: &'a TreeNode, from: Bound<&str>) -> Self {
        Changed {
            a: a.entries
                .range::<str, _>((from, Bound::Unbounded))
                .peekable(),
            b: b.entries
                .range::<str, _>((from, Bound::Unbounded))
                .peekable(),
            seen: 0,
        }
    }
}

impl<'a> Iterator for Changed<'a> {
    type Item = ChangedName<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let order = match (self.a.peek(), self.b.peek()) {
                (None, None) => return None,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some((x, _)), Some((y, _))) => x.cmp(y),
            };
            self.seen += 1;
            let (name, old, new) = match order {
                Ordering::Less => {
                    let (n, e) = self.a.next()?;
                    (n, Some(e), None)
                }
                Ordering::Greater => {
                    let (n, e) = self.b.next()?;
                    (n, None, Some(e))
                }
                Ordering::Equal => {
                    let (n, x) = self.a.next()?;
                    let (_, y) = self.b.next()?;
                    (n, Some(x), Some(y))
                }
            };
            if old != new {
                return Some((name.as_str(), old, new));
            }
        }
    }
}

/// A tree node read for lookups only: its encoded bytes and where each entry
/// starts. Path-history derivation looks up a few names in each directory on
/// a changed path, twice per changeset (old and new tree); decoding a
/// directory of thousands of names into a map of owned names, and dropping
/// it when the cache rotates, cost more than the rest of the derivation.
/// A view costs one pass over the bytes and no allocation per entry.
pub(crate) struct TreeView {
    bytes: Bytes,
    /// Per entry, by name: where its name starts, the name's length, and
    /// where its `TreeEntry` starts.
    index: Vec<(u32, u32, u32)>,
}

impl TreeView {
    /// The view of an encoded tree node, which answers lookups exactly as
    /// the decoded node would. Bytes that are not a canonical encoding
    /// (names out of order, trailing bytes) are decoded as before, with the
    /// same errors, and viewed through their canonical encoding.
    pub(crate) fn parse(bytes: Bytes) -> Result<Self> {
        if let Some(index) = Self::scan(&bytes) {
            return Ok(TreeView { bytes, index });
        }
        let bytes = Bytes::from(TreeNode::decode(&bytes)?.encode());
        let index = Self::scan(&bytes)
            .ok_or_else(|| Error::Encoding("tree node does not re-encode canonically".into()))?;
        Ok(TreeView { bytes, index })
    }

    pub(crate) fn empty() -> Self {
        TreeView::parse(Bytes::from(TreeNode::default().encode())).expect("the empty node parses")
    }

    fn scan(b: &[u8]) -> Option<Vec<(u32, u32, u32)>> {
        u32::try_from(b.len()).ok()?;
        let mut pos = 0;
        let n = varint(b, &mut pos)?;
        let mut index = Vec::with_capacity(n.min(b.len()));
        let mut prev: Option<&[u8]> = None;
        for _ in 0..n {
            let len = varint(b, &mut pos)?;
            let name = b.get(pos..pos.checked_add(len)?)?;
            std::str::from_utf8(name).ok()?;
            if prev.is_some_and(|p| p >= name) {
                return None;
            }
            let name_at = pos;
            pos += len;
            let entry_at = pos;
            // A `TreeEntry`: variant 0 (`File`) with a hash, a kind and a
            // size, or 1 (`Dir`) with a hash. Skipped without decoding: the
            // hash alone is 32 fields to postcard.
            let tag = varint(b, &mut pos)?;
            pos = pos.checked_add(32).filter(|&p| p <= b.len())?;
            match tag {
                0 => {
                    if varint(b, &mut pos)? > 2 {
                        return None;
                    }
                    varint(b, &mut pos)?;
                }
                1 => {}
                _ => return None,
            }
            let pos_after = pos;
            pos = entry_at;
            index.push((
                u32::try_from(name_at).ok()?,
                u32::try_from(len).ok()?,
                u32::try_from(pos).ok()?,
            ));
            pos = pos_after;
            prev = Some(name);
        }
        (pos == b.len()).then_some(index)
    }

    pub(crate) fn get(&self, name: &str) -> Result<Option<TreeEntry>> {
        let Ok(i) = self.index.binary_search_by(|&(at, len, _)| {
            self.bytes[at as usize..(at + len) as usize].cmp(name.as_bytes())
        }) else {
            return Ok(None);
        };
        let at = self.index[i].2 as usize;
        Ok(Some(
            postcard::take_from_bytes::<TreeEntry>(&self.bytes[at..])?.0,
        ))
    }

    /// Every entry in name order.
    pub(crate) fn entries(&self) -> impl Iterator<Item = Result<(&str, TreeEntry)>> + '_ {
        self.index.iter().map(|&(at, len, entry)| {
            // `scan` checked the name is UTF-8.
            let name = std::str::from_utf8(&self.bytes[at as usize..(at + len) as usize])
                .map_err(|e| Error::Encoding(e.to_string()))?;
            let entry = postcard::take_from_bytes::<TreeEntry>(&self.bytes[entry as usize..])?.0;
            Ok((name, entry))
        })
    }

    /// The tree of every subdirectory.
    pub(crate) fn dirs(&self) -> impl Iterator<Item = Hash> + '_ {
        self.index.iter().filter_map(|&(_, _, entry)| {
            // `scan` checked the entry: a tag, 1 for a directory, then a hash.
            let (tag, rest) = self.bytes[entry as usize..].split_first()?;
            let hash = rest.first_chunk::<32>()?;
            (*tag == 1).then_some(Hash(*hash))
        })
    }

    /// About the memory it holds, for cache accounting.
    pub(crate) fn size(&self) -> usize {
        self.bytes.len() + 12 * self.index.len()
    }
}

/// A postcard varint (LEB128, at most 10 bytes) at `pos`, advancing it.
fn varint(b: &[u8], pos: &mut usize) -> Option<usize> {
    let mut v: u64 = 0;
    for i in 0..10 {
        let byte = *b.get(*pos)?;
        *pos += 1;
        if i == 9 && byte > 1 {
            return None;
        }
        v |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return usize::try_from(v).ok();
        }
    }
    None
}

#[cfg(test)]
mod old_walks;
#[cfg(test)]
mod walk_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::FileKind;

    /// A `Modify` that sets a file to the entry the parent tree already
    /// holds is counted, not refused; one that changes anything is not
    /// counted.
    #[tokio::test]
    async fn a_modify_to_the_held_entry_is_counted() {
        use crate::tests::{commit, repo, rp};
        let r = repo();
        let base = commit(&r, &[], &[("a", Some("1\n")), ("d/b", Some("2\n"))], "base").await;
        let root = r.root_tree(base).await.unwrap();
        // Under `base`, which derives its tree if it was created lazily.
        let check = async {
            let Some(TreeEntry::File {
                content,
                kind,
                size,
            }) = r.entry_at(root, "d/b").await.unwrap()
            else {
                panic!("d/b is a file");
            };
            let same = FileChange::Modify {
                content,
                kind,
                size,
            };
            let other = FileChange::Modify {
                content,
                kind: FileKind::Executable,
                size,
            };
            let changes = BTreeMap::from([(rp("d/b"), same.clone())]);
            let built = build_tree(&r, Reads::Repo, root, &changes).await.unwrap();
            assert_eq!((built.noop_modifies, built.root), (1, root));
            let changes = BTreeMap::from([(rp("d/b"), other), (rp("a"), FileChange::Delete)]);
            let built = build_tree(&r, Reads::Repo, root, &changes).await.unwrap();
            assert_eq!(built.noop_modifies, 0);
            // A new path is never one.
            let changes = BTreeMap::from([(rp("c"), same)]);
            let built = build_tree(&r, Reads::Repo, root, &changes).await.unwrap();
            assert_eq!(built.noop_modifies, 0);
            Ok::<(), leep_core::Error>(())
        };
        Repo::under(&[base], Box::pin(check)).await.unwrap();
    }

    fn node(n: usize) -> TreeNode {
        TreeNode {
            entries: (0..n)
                .map(|i| {
                    let e = if i % 3 == 0 {
                        TreeEntry::Dir {
                            tree: Hash([i as u8; 32]),
                        }
                    } else {
                        TreeEntry::File {
                            content: Hash([7; 32]),
                            kind: [FileKind::Regular, FileKind::Executable, FileKind::Symlink]
                                [i % 3],
                            size: (i as u64) << (i % 50),
                        }
                    };
                    (format!("n{i:05}é"), e)
                })
                .collect(),
        }
    }

    /// A view answers every lookup as the decoded node does, including for
    /// bytes that are not a canonical encoding.
    #[test]
    fn tree_views_answer_as_decoded_nodes() {
        for n in [0, 1, 2, 300, 3000] {
            let t = node(n);
            let view = TreeView::parse(Bytes::from(t.encode())).unwrap();
            for (name, e) in &t.entries {
                assert_eq!(view.get(name).unwrap().as_ref(), Some(e));
            }
            for name in ["", "a", "n00001", "zzz"] {
                assert_eq!(view.get(name).unwrap(), None);
            }
        }
        // Names out of order and a duplicate: postcard decodes them into the
        // map, the last duplicate winning.
        let a = TreeEntry::Dir {
            tree: Hash([1; 32]),
        };
        let b = TreeEntry::Dir {
            tree: Hash([2; 32]),
        };
        let pairs = vec![
            ("y".to_string(), a.clone()),
            ("x".to_string(), a.clone()),
            ("y".to_string(), b.clone()),
        ];
        let bytes = postcard::to_stdvec(&pairs).unwrap();
        let decoded = TreeNode::decode(&bytes).unwrap();
        let view = TreeView::parse(Bytes::from(bytes)).unwrap();
        for name in ["x", "y", "z"] {
            assert_eq!(view.get(name).unwrap().as_ref(), decoded.entries.get(name));
        }
        // Damage is the decoder's error.
        let mut bytes = node(5).encode();
        bytes.truncate(bytes.len() - 3);
        assert!(TreeView::parse(Bytes::from(bytes)).is_err());
    }
}
