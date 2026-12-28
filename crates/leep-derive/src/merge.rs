//! Three-way tree merge, plus `merge` and `rebase` built on it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use leep_core::agent::Grants;
use leep_core::api::{Conflict, DiffEntry, FileInfo, MergeRequest, MergeResponse, RebaseResponse};
use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::squash_of::SquashOf;
use leep_core::{
    Changeset, ChangesetId, Error, FileChange, FileKind, Hash, RepoPath, Result, TreeEntry,
    TreeNode,
};

use crate::changeset_gc::RescueBy;
use crate::conflict_renames::{Merged, Side, RENAME_BUDGET};
use crate::squash_of::StackSquashes;
use crate::text_merge::{merge3_async, MergeWork, TooCostly, DEFAULT_MARKER_LEN};
use crate::{ConflictPolicy, Repo};

/// Merges remembered as clean outside a path scope; forgotten together when
/// there are more.
const MAX_CLEAN_MERGES: usize = 10_000;

/// Each with a hash of the path scopes it was found clean outside of.
pub(crate) type CleanMerges = std::collections::HashSet<(ChangesetId, Hash)>;

fn clean_key(id: ChangesetId, grants: &Grants) -> (ChangesetId, Hash) {
    let paths: BTreeSet<&String> = grants.paths.iter().collect();
    (id, Hash::of_blob(format!("{paths:?}").as_bytes()))
}

/// Result of merging `theirs` into `ours`: `changes` are relative to `ours`.
pub(crate) struct TreeMerge {
    pub changes: BTreeMap<RepoPath, FileChange>,
    pub conflicts: Vec<Conflict>,
}

enum Resolved {
    Keep,
    Set(FileChange),
    Conflict(Option<String>),
}

pub(crate) fn same(a: &Option<FileInfo>, b: &Option<FileInfo>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.content == b.content && a.kind == b.kind,
        _ => false,
    }
}

fn as_change(i: &Option<FileInfo>) -> FileChange {
    match i {
        Some(i) => FileChange::Modify {
            content: i.content,
            kind: i.kind,
            size: i.size,
        },
        None => FileChange::Delete,
    }
}

/// Deepest nesting of virtual bases: a merge of bases whose own bases
/// criss-cross merges theirs, and so on. Past it a disputed path is a
/// conflict, as without a virtual base.
pub(crate) const MAX_VIRTUAL_DEPTH: usize = 4;

/// The file a merge of two bases leaves at `path`, `first` being the first
/// base's file there: `None` where that merge conflicts.
fn virtual_file(
    vm: &TreeMerge,
    path: &RepoPath,
    first: &Option<FileInfo>,
) -> Option<Option<FileInfo>> {
    if vm.conflicts.iter().any(|c| &c.path == path) {
        return None;
    }
    Some(match vm.changes.get(path) {
        None => first.clone(),
        Some(FileChange::Delete) => None,
        Some(FileChange::Modify {
            content,
            kind,
            size,
        }) => Some(FileInfo {
            path: path.clone(),
            content: *content,
            kind: *kind,
            size: *size,
        }),
    })
}

/// The answer when the text merge of `path` was refused. Not a conflict: the
/// server did not look whether the two sides disagree.
fn too_costly(path: &RepoPath) -> Error {
    if !crate::land_check::checking() {
        metrics::counter!("leep_text_merges_refused_total").increment(1);
    }
    Error::Invalid(format!(
        "cannot merge {path}: both sides changed it and their versions differ in too many \
         lines for the server to merge; make one side's change again on top of the other \
         side's version of the file"
    ))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Repo {
    pub(crate) async fn text(&self, info: Option<&FileInfo>) -> Result<Option<String>> {
        let Some(i) = info else {
            return Ok(Some(String::new()));
        };
        let data = self
            .read_content(&i.content)
            .await?
            .ok_or_else(|| Error::Storage(format!("blob {} missing", i.content)))?;
        Ok(String::from_utf8(data.to_vec()).ok())
    }

    async fn resolve3(
        &self,
        base: &Option<FileInfo>,
        ours: &Option<FileInfo>,
        theirs: &Option<FileInfo>,
        work: &MergeWork,
    ) -> Result<Resolved> {
        if same(ours, theirs) || same(theirs, base) {
            return Ok(Resolved::Keep);
        }
        if same(ours, base) {
            return Ok(Resolved::Set(as_change(theirs)));
        }
        let (Some(o), Some(t)) = (ours, theirs) else {
            return Ok(Resolved::Conflict(None));
        };
        // Both sides changed differently: resolve kind and content separately.
        let base_kind = base.as_ref().map(|b| b.kind);
        let kind = if o.kind == t.kind {
            o.kind
        } else if base_kind == Some(o.kind) {
            t.kind
        } else if base_kind == Some(t.kind) {
            o.kind
        } else {
            return Ok(Resolved::Conflict(None));
        };
        let base_content = base.as_ref().map(|b| b.content);
        let content = if o.content == t.content || base_content == Some(t.content) {
            o.content
        } else if base_content == Some(o.content) {
            t.content
        } else {
            if o.kind == FileKind::Symlink || t.kind == FileKind::Symlink {
                return Ok(Resolved::Conflict(None));
            }
            if !work.merges_text_of(o.path.as_str()) {
                return Ok(Resolved::Conflict(None));
            }
            let (b, ot, th) = (
                self.text(base.as_ref()).await?,
                self.text(Some(o)).await?,
                self.text(Some(t)).await?,
            );
            let (Some(b), Some(ot), Some(th)) = (b, ot, th) else {
                return Ok(Resolved::Conflict(None));
            };
            let merged = merge3_async(b, ot, th, DEFAULT_MARKER_LEN, work)
                .await?
                .map_err(|TooCostly| too_costly(&o.path))?;
            match merged {
                // A merge result the blob store would refuse (ADR 0041) is
                // left to the caller to resolve.
                Ok(merged) if leep_core::hash::is_object_preimage(merged.as_bytes()) => {
                    return Ok(Resolved::Conflict(None));
                }
                Ok(merged) => {
                    let bytes = Bytes::from(merged.into_bytes());
                    let size = bytes.len() as u64;
                    let content = if work.stores() {
                        self.put_blob(bytes).await?
                    } else {
                        Hash::of_blob(&bytes)
                    };
                    return Ok(Resolved::Set(FileChange::Modify {
                        content,
                        kind,
                        size,
                    }));
                }
                Err(marked) => return Ok(Resolved::Conflict(Some(marked))),
            }
        };
        let size = if content == o.content { o.size } else { t.size };
        let new = FileChange::Modify {
            content,
            kind,
            size,
        };
        if new == as_change(ours) {
            Ok(Resolved::Keep)
        } else {
            Ok(Resolved::Set(new))
        }
    }

    /// Would setting `p` clash with a file/directory already in `ours`?
    /// `at` holds `ours`' entry at `p` and at each of its directories.
    async fn collides(
        &self,
        at: &HashMap<String, Option<TreeEntry>>,
        p: &RepoPath,
        changes: &BTreeMap<RepoPath, FileChange>,
    ) -> Result<bool> {
        let mut prefix = String::new();
        for comp in p.components() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(comp);
            let entry = at.get(&prefix).cloned().flatten();
            if prefix == p.as_str() {
                let Some(TreeEntry::Dir { tree }) = entry else {
                    return Ok(false);
                };
                // The file fits only if every file `ours` has below `p` goes:
                // `ours` may have added some there since the base.
                let below = self.diff_trees(TreeNode::empty_hash(), tree, "").await?;
                return Ok(below.iter().any(|e| {
                    let path = format!("{}/{}", p.as_str(), e.path.as_str());
                    !RepoPath::new(path)
                        .ok()
                        .is_some_and(|q| changes.get(&q) == Some(&FileChange::Delete))
                }));
            }
            match entry {
                Some(TreeEntry::File { .. }) => {
                    let deleted = RepoPath::new(prefix.clone())
                        .ok()
                        .is_some_and(|q| changes.get(&q) == Some(&FileChange::Delete));
                    if !deleted {
                        return Ok(true);
                    }
                }
                Some(TreeEntry::Dir { .. }) => {}
                None => return Ok(false),
            }
        }
        Ok(false)
    }

    /// `ours`' entries at `p` and its directories, one `entry_at` each: the
    /// oracle for the batched read.
    #[cfg(test)]
    async fn walk_entries(
        &self,
        ours: Hash,
        p: &RepoPath,
    ) -> Result<HashMap<String, Option<TreeEntry>>> {
        let mut out = HashMap::new();
        let s = p.as_str();
        for k in s.match_indices('/').map(|(i, _)| &s[..i]).chain([s]) {
            out.insert(k.to_string(), self.entry_at(ours, k).await?);
        }
        Ok(out)
    }

    /// Three-way merge of trees; `changes` apply on top of `ours`.
    ///
    /// Only `theirs` is diffed against `base`. `ours` is read at the paths
    /// that diff names and nowhere else, so a merge costs the size of
    /// `theirs`' change, not of everything `ours` did since `base` (a land
    /// onto a busy ref). The file `ours` has at a path is what a full diff
    /// from `base` would give there: the diff's new side where it lists
    /// the path, and otherwise `base`'s file, which `ours` still has.
    pub(crate) async fn merge_trees(
        &self,
        base: Hash,
        ours: Hash,
        theirs: Hash,
        work: &MergeWork,
    ) -> Result<TreeMerge> {
        self.merge_trees_as(base, ours, theirs, ConflictPolicy::Merge, work)
            .await
    }

    /// [`Repo::merge_trees`] under `policy`: [`ConflictPolicy::Strict`]
    /// answers every path both sides changed since `base` as a conflict,
    /// even one a three-way merge would resolve (ADR 0066).
    pub(crate) async fn merge_trees_as(
        &self,
        base: Hash,
        ours: Hash,
        theirs: Hash,
        policy: ConflictPolicy,
        work: &MergeWork,
    ) -> Result<TreeMerge> {
        let theirs_diff = self.diff_trees(base, theirs, "").await?;
        let paths: Vec<&RepoPath> = theirs_diff.iter().map(|e| &e.path).collect();
        let ours_at: HashMap<RepoPath, Option<FileInfo>> = if ours == base {
            HashMap::new()
        } else {
            self.files_at(ours, &paths).await?
        };
        self.resolve_merge(ours, theirs_diff, ours_at, policy, work)
            .await
    }

    /// [`Repo::merge_trees`] the way it was before it read `ours` only at
    /// `theirs`' paths: from a diff of the whole of `ours` against `base`.
    /// The oracle the restricted read is checked against.
    #[cfg(test)]
    pub(crate) async fn merge_trees_full(
        &self,
        base: Hash,
        ours: Hash,
        theirs: Hash,
    ) -> Result<TreeMerge> {
        let ours_diff: HashMap<RepoPath, Option<FileInfo>> = self
            .diff_trees(base, ours, "")
            .await?
            .into_iter()
            .map(|e| (e.path, e.new))
            .collect();
        let theirs_diff = self.diff_trees(base, theirs, "").await?;
        let ours_at = theirs_diff
            .iter()
            .filter_map(|e| Some((e.path.clone(), ours_diff.get(&e.path)?.clone())))
            .collect();
        self.resolve_merge(
            ours,
            theirs_diff,
            ours_at,
            ConflictPolicy::Merge,
            &MergeWork::new(),
        )
        .await
    }

    /// Resolve each entry of `theirs_diff` against `ours`' file at its path
    /// (`ours_at`; a path missing there is unchanged from `base`).
    async fn resolve_merge(
        &self,
        ours: Hash,
        theirs_diff: Vec<DiffEntry>,
        mut ours_at: HashMap<RepoPath, Option<FileInfo>>,
        policy: ConflictPolicy,
        work: &MergeWork,
    ) -> Result<TreeMerge> {
        let mut changes = BTreeMap::new();
        let mut conflicts = Vec::new();
        let mut taken = Vec::new();
        for e in theirs_diff {
            let our_info = match ours_at.remove(&e.path) {
                Some(n) => n,
                None => e.old.clone(),
            };
            // Strict: a path both sides changed is the land's to redo,
            // unless both made the same change, where nothing differs.
            if policy == ConflictPolicy::Strict && our_info != e.old && !same(&our_info, &e.new) {
                conflicts.push(Conflict {
                    path: e.path,
                    base: e.old,
                    ours: our_info,
                    theirs: e.new,
                    merged_with_markers: None,
                    renamed: None,
                    rename_unsearched: false,
                });
                continue;
            }
            match self.resolve3(&e.old, &our_info, &e.new, work).await? {
                Resolved::Keep => {}
                Resolved::Set(c) => {
                    changes.insert(e.path.clone(), c);
                    taken.push((e.path, e.old, our_info, e.new));
                }
                Resolved::Conflict(m) => conflicts.push(Conflict {
                    path: e.path,
                    base: e.old,
                    ours: our_info,
                    theirs: e.new,
                    merged_with_markers: m,
                    renamed: None,
                    rename_unsearched: false,
                }),
            }
        }
        // `ours`' entries at every modified path and its directories, in
        // one batched read per level, for the collision checks.
        let mut wanted: BTreeSet<&str> = BTreeSet::new();
        for (path, ..) in &taken {
            if matches!(changes.get(path), Some(FileChange::Modify { .. })) {
                let s = path.as_str();
                wanted.extend(s.match_indices('/').map(|(i, _)| &s[..i]));
                wanted.insert(s);
            }
        }
        let wanted: Vec<&str> = wanted.into_iter().collect();
        let at = if wanted.is_empty() {
            HashMap::new()
        } else {
            self.entries_at(ours, &wanted).await?
        };
        for (path, old, our_info, new) in taken {
            let modify = matches!(changes.get(&path), Some(FileChange::Modify { .. }));
            // Under test, every check is made both ways: from the batched
            // entries and by walking `ours` from its root.
            #[cfg(test)]
            if modify {
                let walked = self.walk_entries(ours, &path).await?;
                assert_eq!(
                    self.collides(&at, &path, &changes).await?,
                    self.collides(&walked, &path, &changes).await?,
                    "{path}"
                );
            }
            if modify && self.collides(&at, &path, &changes).await? {
                changes.remove(&path);
                conflicts.push(Conflict {
                    path,
                    base: old,
                    ours: our_info,
                    theirs: new,
                    merged_with_markers: None,
                    renamed: None,
                    rename_unsearched: false,
                });
            }
        }
        conflicts.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(TreeMerge { changes, conflicts })
    }

    pub(crate) async fn tree_or_empty(&self, id: Option<ChangesetId>) -> Result<Hash> {
        match id {
            Some(id) => self.root_tree(id).await,
            None => Ok(TreeNode::empty_hash()),
        }
    }

    /// Three-way merge of changesets `ours` and `theirs` against their merge
    /// bases. With one base this is [`Repo::merge_trees`]. In a criss-cross
    /// there are several, and the merge is made against the first, then
    /// every path the bases disagree on is resolved against each of them:
    /// a path whose answers differ is a conflict, though any one base would
    /// have taken a side's version without one (ADR 0071).
    pub(crate) async fn merge_changesets(
        &self,
        ours: ChangesetId,
        theirs: ChangesetId,
    ) -> Result<TreeMerge> {
        self.merge_changesets_at(ours, theirs, 0, &MergeWork::new())
            .await
    }

    /// [`Repo::merge_changesets`] as the `depth`th nested merge of bases
    /// (see [`Repo::reconcile_bases`]).
    fn merge_changesets_at<'a>(
        &'a self,
        ours: ChangesetId,
        theirs: ChangesetId,
        depth: usize,
        work: &'a MergeWork,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<TreeMerge>> + Send + 'a>> {
        Box::pin(async move {
            let bases = self.merge_bases(ours, theirs).await?;
            let mut under = vec![ours, theirs];
            under.extend(&bases);
            let merge = async {
                let (ours, theirs) = (self.root_tree(ours).await?, self.root_tree(theirs).await?);
                let first = self.tree_or_empty(bases.first().copied()).await?;
                let mut m = self.merge_trees(first, ours, theirs, work).await?;
                if bases.len() > 1 {
                    let mut trees = vec![first];
                    for &b in &bases[1..] {
                        trees.push(self.root_tree(b).await?);
                    }
                    self.reconcile_bases(&bases, &trees, ours, theirs, &mut m, depth, work)
                        .await?;
                }
                Ok(m)
            };
            Repo::reading_under(&under, Box::pin(merge)).await
        })
    }

    /// Make `m`, merged against `bases[0]`, a conflict at every path where
    /// the merge against another of `bases` would end differently. A path
    /// all bases agree on resolves the same against each, so only paths some
    /// base changes relative to `bases[0]` are looked at.
    ///
    /// Before such a path becomes a conflict, two bases are merged with
    /// each other (a virtual base, ADR 0071's amendment). If the bases
    /// merge cleanly at the path, and one side's file is both a base's file
    /// and that virtual base's, that side only carries what the bases
    /// already settled, and the other side's change is taken. This is the
    /// common case of a file one side never touched after both lines merged
    /// the same work at different points. `bases` are the root trees of the
    /// changesets `base_ids`.
    #[allow(clippy::too_many_arguments)]
    async fn reconcile_bases(
        &self,
        base_ids: &[ChangesetId],
        bases: &[Hash],
        ours: Hash,
        theirs: Hash,
        m: &mut TreeMerge,
        depth: usize,
        work: &MergeWork,
    ) -> Result<()> {
        let mut disputed: BTreeSet<RepoPath> = BTreeSet::new();
        for &b in &bases[1..] {
            disputed.extend(
                self.diff_trees(bases[0], b, "")
                    .await?
                    .into_iter()
                    .map(|e| e.path),
            );
        }
        if disputed.is_empty() {
            return Ok(());
        }
        let paths: Vec<&RepoPath> = disputed.iter().collect();
        let ours_at = self.files_at(ours, &paths).await?;
        let theirs_at = self.files_at(theirs, &paths).await?;
        let mut bases_at = Vec::with_capacity(bases.len());
        for &b in bases {
            bases_at.push(self.files_at(b, &paths).await?);
        }
        let key = |f: &Option<FileInfo>| f.as_ref().map(|f| (f.content, f.kind));
        let mut virtual_base: Option<TreeMerge> = None;
        for path in disputed {
            let (o, t) = (&ours_at[&path], &theirs_at[&path]);
            // What the path ends as against each base; `None` for a conflict.
            let mut outcome = None;
            let mut agree = true;
            for at in &bases_at {
                let end = match self.resolve3(&at[&path], o, t, work).await? {
                    Resolved::Keep => Some(key(o)),
                    Resolved::Set(FileChange::Modify { content, kind, .. }) => {
                        Some(Some((content, kind)))
                    }
                    Resolved::Set(FileChange::Delete) => Some(None),
                    Resolved::Conflict(_) => None,
                };
                match (&outcome, end) {
                    (_, None) => {
                        agree = false;
                        break;
                    }
                    (None, Some(e)) => outcome = Some(e),
                    (Some(prev), Some(e)) if *prev != e => {
                        agree = false;
                        break;
                    }
                    _ => {}
                }
            }
            if agree {
                continue;
            }
            if base_ids.len() == 2 && depth < MAX_VIRTUAL_DEPTH {
                if virtual_base.is_none() {
                    virtual_base = Some(
                        self.merge_changesets_at(base_ids[0], base_ids[1], depth + 1, work)
                            .await?,
                    );
                }
                let vm = virtual_base.as_ref().expect("just set");
                let settled = |f: &Option<FileInfo>| {
                    virtual_file(vm, &path, &bases_at[0][&path]).is_some_and(|v| same(f, &v))
                        && bases_at.iter().any(|at| same(&at[&path], f))
                };
                let take = if !same(o, t) && settled(o) {
                    Some(as_change(t))
                } else if !same(o, t) && settled(t) {
                    None
                } else {
                    m.changes.remove(&path);
                    m.conflicts.retain(|c| c.path != path);
                    m.conflicts.push(Conflict {
                        path: path.clone(),
                        base: bases_at[0][&path].clone(),
                        ours: o.clone(),
                        theirs: t.clone(),
                        merged_with_markers: None,
                        renamed: None,
                        rename_unsearched: false,
                    });
                    continue;
                };
                m.conflicts.retain(|c| c.path != path);
                match take {
                    Some(change) => {
                        let modify = matches!(change, FileChange::Modify { .. });
                        m.changes.insert(path.clone(), change);
                        if modify {
                            let s = path.as_str();
                            let wanted: Vec<&str> = s
                                .match_indices('/')
                                .map(|(i, _)| &s[..i])
                                .chain([s])
                                .collect();
                            let at = self.entries_at(ours, &wanted).await?;
                            if self.collides(&at, &path, &m.changes).await? {
                                m.changes.remove(&path);
                                m.conflicts.push(Conflict {
                                    path: path.clone(),
                                    base: bases_at[0][&path].clone(),
                                    ours: o.clone(),
                                    theirs: t.clone(),
                                    merged_with_markers: None,
                                    renamed: None,
                                    rename_unsearched: false,
                                });
                            }
                        }
                    }
                    None => {
                        m.changes.remove(&path);
                    }
                }
                continue;
            }
            m.changes.remove(&path);
            m.conflicts.retain(|c| c.path != path);
            m.conflicts.push(Conflict {
                path: path.clone(),
                base: bases_at[0][&path].clone(),
                ours: o.clone(),
                theirs: t.clone(),
                merged_with_markers: None,
                renamed: None,
                rename_unsearched: false,
            });
        }
        m.conflicts.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(())
    }

    /// Three-way merge of two changesets into a new merge changeset with
    /// parents `[ours, theirs]`, or the list of conflicts.
    pub async fn merge(&self, req: MergeRequest) -> Result<MergeResponse> {
        self.merge_by(req, None).await
    }

    /// [`Repo::merge`] for an authenticated caller: the merge is stored with
    /// a `created-by-v1` row naming `principal`, written only if the merge
    /// is new, as `POST /v1/changesets` does (ADR 0086). Without it a token
    /// could make a changeset through a merge and then attest it (ADR 0091).
    pub async fn merge_by(
        &self,
        req: MergeRequest,
        principal: Option<&str>,
    ) -> Result<MergeResponse> {
        let [ours, theirs] = req.parents;
        self.rescue_changesets(&[ours, theirs], RescueBy::Create)
            .await?;
        let m = self.merge_changesets(ours, theirs).await?;
        if !m.conflicts.is_empty() {
            let mut conflicts = m.conflicts;
            let merged = async {
                let base_at = self.merge_bases(ours, theirs).await?.first().copied();
                Ok(Merged {
                    base: self.tree_or_empty(base_at).await?,
                    base_at,
                    ours: Side {
                        tree: self.root_tree(ours).await?,
                        at: ours,
                    },
                    theirs: Side {
                        tree: self.root_tree(theirs).await?,
                        at: theirs,
                    },
                })
            };
            Box::pin(self.name_conflict_renames(
                &mut conflicts,
                merged,
                &[ours, theirs],
                principal,
                RENAME_BUDGET,
            ))
            .await;
            return Ok(MergeResponse::Conflicts {
                conflicts,
                clean: m.changes,
            });
        }
        let cs = Changeset {
            parents: vec![ours, theirs],
            author: req.authorship.author,
            timestamp: req.authorship.timestamp.unwrap_or_else(now),
            message: req.message,
            changes: m.changes,
            extra: req.extra,
        };
        let id = match principal {
            Some(p) => {
                let (cs, id) = crate::repo::changeset_id(cs).await?;
                let if_new = vec![crate::review_requests::created_by_row(id, p)];
                self.store_changeset_as(cs, id, false, Vec::new(), if_new)
                    .await?
            }
            None => self.store_server_changeset(cs).await?,
        };
        Ok(MergeResponse::Merged { id })
    }

    /// A path outside the path scopes of `grants` where the merge `id` holds
    /// something else than Leep's own merge of its parents would: the merge
    /// wrote it, whichever parent its recorded changes are relative to.
    /// `None` when there is none. A path the parents conflict on counts, as
    /// only a writer can settle it.
    ///
    /// Makes that merge again, storing no merged text: a diff of the second parent
    /// against each merge base, reads of the first parent at its paths, and
    /// the text merge of each file outside the scopes that both sides
    /// changed (`Invalid` if one is too large to merge). Texts inside the
    /// scopes are not looked at. A merge found clean is remembered.
    pub async fn merge_writes_outside(
        &self,
        id: ChangesetId,
        grants: &Grants,
    ) -> Result<Option<RepoPath>> {
        if self.merge_known_clean(id, grants) {
            return Ok(None);
        }
        let found = self.find_merge_write(id, grants).await?;
        if found.is_none() {
            let mut known = self.clean_merges.lock().unwrap();
            if known.len() >= MAX_CLEAN_MERGES {
                known.clear();
            }
            known.insert(clean_key(id, grants));
        }
        Ok(found)
    }

    /// Whether [`Repo::merge_writes_outside`] answers `None` from memory.
    /// Both a merge and its parents are immutable, so it stays true.
    pub fn merge_known_clean(&self, id: ChangesetId, grants: &Grants) -> bool {
        let known = self.clean_merges.lock().unwrap();
        known.contains(&clean_key(id, grants))
    }

    async fn find_merge_write(&self, id: ChangesetId, grants: &Grants) -> Result<Option<RepoPath>> {
        let cs = self.get_changeset(id).await?;
        let mut under = vec![id];
        under.extend(&cs.parents);
        Repo::reading_under(&under, Box::pin(self.find_merge_write_in(id, cs, grants))).await
    }

    async fn find_merge_write_in(
        &self,
        id: ChangesetId,
        cs: Changeset,
        grants: &Grants,
    ) -> Result<Option<RepoPath>> {
        let outside = |p: &RepoPath| !grants.path_allowed(p.as_str());
        let &[ours, theirs] = &cs.parents[..] else {
            // Leep makes no merge of more than two, so there is none to
            // compare with: it must equal every parent.
            let tree = self.root_tree(id).await?;
            for p in cs.parents.iter() {
                let diff = self.diff_trees(self.root_tree(*p).await?, tree, "").await?;
                if let Some(e) = diff.into_iter().find(|e| outside(&e.path)) {
                    return Ok(Some(e.path));
                }
            }
            return Ok(None);
        };
        let scopes = grants.clone();
        let work = MergeWork::comparing(Arc::new(move |p| !scopes.path_allowed(p)));
        let clean = self.merge_changesets_at(ours, theirs, 0, &work).await?;
        if let Some(c) = clean.conflicts.into_iter().find(|c| outside(&c.path)) {
            return Ok(Some(c.path));
        }
        // Both are relative to the first parent; a recorded change may also
        // repeat what that parent has.
        let differ: Vec<&RepoPath> = cs
            .changes
            .keys()
            .chain(clean.changes.keys())
            .filter(|p| outside(p) && cs.changes.get(*p) != clean.changes.get(*p))
            .collect();
        if differ.is_empty() {
            return Ok(None);
        }
        let before = self.files_at(self.root_tree(ours).await?, &differ).await?;
        let ends = |changes: &BTreeMap<RepoPath, FileChange>, p: &RepoPath| match changes.get(p) {
            Some(FileChange::Modify { content, kind, .. }) => Some((*content, *kind)),
            Some(FileChange::Delete) => None,
            None => before
                .get(p)
                .and_then(|f| f.as_ref())
                .map(|f| (f.content, f.kind)),
        };
        Ok(differ
            .into_iter()
            .find(|p| ends(&cs.changes, p) != ends(&clean.changes, p))
            .cloned())
    }

    /// Replay `cs`'s changes (relative to its first parent) onto `onto`.
    pub async fn rebase(&self, cs: ChangesetId, onto: ChangesetId) -> Result<RebaseResponse> {
        self.rebase_by(cs, onto, None).await
    }

    /// [`Repo::rebase`] for `principal`, who reads the paths its conflicts
    /// name (ADR 0147).
    pub async fn rebase_by(
        &self,
        cs: ChangesetId,
        onto: ChangesetId,
        principal: Option<&str>,
    ) -> Result<RebaseResponse> {
        let resp = self
            .rebase_as(cs, onto, ConflictPolicy::Merge, &MergeWork::new())
            .await?;
        let RebaseResponse::Conflicts {
            mut conflicts,
            clean,
        } = resp
        else {
            return Ok(resp);
        };
        let merged = async {
            let parent = self.get_changeset(cs).await?.parents.first().copied();
            Ok(Merged {
                base: self.tree_or_empty(parent).await?,
                base_at: parent,
                ours: Side {
                    tree: self.root_tree(onto).await?,
                    at: onto,
                },
                theirs: Side {
                    tree: self.root_tree(cs).await?,
                    at: cs,
                },
            })
        };
        Box::pin(self.name_conflict_renames(
            &mut conflicts,
            merged,
            &[cs, onto],
            principal,
            RENAME_BUDGET,
        ))
        .await;
        Ok(RebaseResponse::Conflicts { conflicts, clean })
    }

    /// [`Repo::rebase`] with `policy` deciding same-path overlaps.
    pub(crate) async fn rebase_as(
        &self,
        cs: ChangesetId,
        onto: ChangesetId,
        policy: ConflictPolicy,
        work: &MergeWork,
    ) -> Result<RebaseResponse> {
        let ids = [cs];
        self.rebase_in(cs, onto, policy, work, &mut StackSquashes::new(&ids))
            .await
    }

    /// [`Repo::rebase_as`] as one member of a land's stack, whose squash
    /// rows `squashes` reads together.
    pub(crate) async fn rebase_in(
        &self,
        cs: ChangesetId,
        onto: ChangesetId,
        policy: ConflictPolicy,
        work: &MergeWork,
        squashes: &mut StackSquashes<'_>,
    ) -> Result<RebaseResponse> {
        // The copy's link names `cs`, and its parent is `onto`.
        self.rescue_changesets(&[cs, onto], RescueBy::Create)
            .await?;
        // Not the rest of it: it names every file it changes, and the merge
        // below can take long.
        let parents = self.get_changeset(cs).await?.parents;
        if parents.len() > 1 {
            return Err(Error::Invalid("cannot rebase a merge changeset".into()));
        }
        if parents.first() == Some(&onto) {
            return Ok(RebaseResponse::Rebased { id: cs });
        }
        self.get_changeset(onto).await?;
        let mut under = vec![cs, onto];
        under.extend(parents.first());
        let merge = async {
            self.merge_trees_as(
                self.tree_or_empty(parents.first().copied()).await?,
                self.root_tree(onto).await?,
                self.root_tree(cs).await?,
                policy,
                work,
            )
            .await
        };
        let m = Repo::reading_under(&under, Box::pin(merge)).await?;
        if !m.conflicts.is_empty() {
            return Ok(RebaseResponse::Conflicts {
                conflicts: m.conflicts,
                clean: m.changes,
            });
        }
        let squash = squashes.get(self, cs).await?;
        let id = self.rebased_copy(cs, onto, m.changes, squash).await?;
        Ok(RebaseResponse::Rebased { id })
    }

    /// Store `cs`'s copy on `onto` with `changes`, linked to `cs`. The link is
    /// written with the copy, so a copy never exists without it (on stores
    /// with atomic writes) and is never linked before it exists (on any
    /// store). `changes` may be empty: `onto` already has what `cs` does.
    /// `squash` is `cs`'s `squash-of-v1` row, if it has one.
    pub(crate) async fn rebased_copy(
        &self,
        cs: ChangesetId,
        onto: ChangesetId,
        changes: BTreeMap<RepoPath, FileChange>,
        squash: Option<SquashOf>,
    ) -> Result<ChangesetId> {
        let Changeset {
            author,
            timestamp,
            message,
            mut extra,
            ..
        } = self.get_changeset(cs).await?;
        extra.insert(EXTRA_REBASED_FROM.into(), cs.to_string());
        let copy = Changeset {
            parents: vec![onto],
            author,
            timestamp,
            message,
            changes,
            extra,
        };
        let (copy, copy_id) = crate::repo::changeset_id(copy).await?;
        let link = Self::rebase_link(copy_id, cs);
        // A squash's copy holds what the squash holds (ADR 0129), under the
        // same rule: only the write that inserts the copy writes the row.
        let if_new = match squash {
            Some(row) => {
                let mut rows = vec![crate::squash_of::squash_row(copy_id, &row)];
                // The original's looks row, or the looks read again where it
                // has none (a squash an older server made or copied).
                let looks = match self.squash_looks(cs, &row).await? {
                    Some(looks) => Some(looks),
                    None => self.looks_of(&row).await?,
                };
                if let Some(looks) = looks {
                    rows.push(crate::squash_of::looks_row(copy_id, &looks));
                }
                rows
            }
            None => Vec::new(),
        };
        self.store_changeset_as(copy, copy_id, false, vec![link], if_new)
            .await
    }
}
