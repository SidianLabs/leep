//! The listing and diff walks as they were before pages read only what
//! they return, kept to check that the new walks give the same items in the
//! same order for every cursor and page size.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use leep_core::api::{DiffEntry, FileInfo};
use leep_core::{ChangesetId, Hash, RepoPath, Result, TreeEntry, TreeNode};

use super::{dir_follows, dir_key, file_info, join, TREE_BATCH};
use crate::Repo;

impl Repo {
    pub(super) async fn old_files_after(
        &self,
        id: ChangesetId,
        prefix: &str,
        after: Option<&str>,
        want: usize,
    ) -> Result<Vec<FileInfo>> {
        let prefix = prefix.trim_matches('/');
        let root = self.root_tree(id).await?;
        let mut q: OldQueue<FileInfo, Hash> = OldQueue::new(after);
        let add = |q: &mut OldQueue<FileInfo, Hash>, path: String, e: TreeEntry| -> Result<()> {
            match e {
                TreeEntry::Dir { tree } => q.dir(path, tree),
                f => {
                    if q.wants(&path) {
                        let info = file_info(RepoPath::new(path.clone())?, &f);
                        q.ready.extend(info.map(|i| (path, i)));
                    }
                }
            }
            Ok(())
        };
        if let Some(e) = self.entry_at(root, prefix).await? {
            add(&mut q, prefix.to_string(), e)?;
        }
        let mut out = Vec::new();
        while out.len() < want {
            match q.next() {
                OldNext::Done => break,
                OldNext::Ready(f) => out.push(f),
                OldNext::Read => {
                    let batch = q.take_dirs((want - out.len()).min(TREE_BATCH));
                    let hashes: Vec<Hash> = batch.iter().map(|(_, t)| *t).collect();
                    let nodes = self.read_trees_shared(&hashes).await?;
                    for ((p, _), node) in batch.iter().zip(nodes) {
                        for (name, child) in &node.entries {
                            add(&mut q, join(p, name), child.clone())?;
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    pub(super) async fn old_diff_trees_after(
        &self,
        from: Hash,
        to: Hash,
        prefix: &str,
        after: Option<&str>,
        want: usize,
    ) -> Result<Vec<DiffEntry>> {
        type Pair = (Option<Hash>, Option<Hash>);
        let prefix = prefix.trim_matches('/');
        let mut q: OldQueue<DiffEntry, Pair> = OldQueue::new(after);
        let dir_of = |e: &Option<TreeEntry>| match e {
            Some(TreeEntry::Dir { tree }) => Some(*tree),
            _ => None,
        };
        let is_file = |e: &Option<TreeEntry>| matches!(e, Some(TreeEntry::File { .. }));
        let add = |q: &mut OldQueue<DiffEntry, Pair>,
                   path: String,
                   old: Option<TreeEntry>,
                   new: Option<TreeEntry>|
         -> Result<()> {
            if old == new {
                return Ok(());
            }
            let (old_dir, new_dir) = (dir_of(&old), dir_of(&new));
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
                q.ready.insert(path.clone(), entry);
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
        let mut out = Vec::new();
        while out.len() < want {
            match q.next() {
                OldNext::Done => break,
                OldNext::Ready(e) => out.push(e),
                OldNext::Read => {
                    let batch = q.take_dirs((want - out.len()).min(TREE_BATCH / 2));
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
                        let names: BTreeSet<&String> =
                            a.entries.keys().chain(b.entries.keys()).collect();
                        for name in names {
                            let (old, new) = (a.entries.get(name), b.entries.get(name));
                            if old == new {
                                continue;
                            }
                            add(&mut q, join(&path, name), old.cloned(), new.cloned())?;
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

struct OldQueue<T, D> {
    ready: BTreeMap<String, T>,
    dirs: BTreeMap<String, (String, D)>,
    after: Option<String>,
}

enum OldNext<T> {
    Ready(T),
    /// The next item is under an unread directory.
    Read,
    Done,
}

impl<T, D> OldQueue<T, D> {
    fn new(after: Option<&str>) -> Self {
        OldQueue {
            ready: BTreeMap::new(),
            dirs: BTreeMap::new(),
            after: after.map(str::to_string),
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

    fn next(&mut self) -> OldNext<T> {
        let read = match (self.ready.first_key_value(), self.dirs.first_key_value()) {
            (None, None) => return OldNext::Done,
            (Some((r, _)), Some((d, _))) => d < r,
            (r, _) => r.is_none(),
        };
        if read {
            return OldNext::Read;
        }
        self.ready
            .pop_first()
            .map_or(OldNext::Done, |(_, item)| OldNext::Ready(item))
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
