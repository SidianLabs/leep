use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures_util::stream::{self, StreamExt};
use gix::bstr::ByteSlice;
use gix::objs::tree::EntryKind;
use gix::ObjectId;
use leep_core::{ChangesetId, DerivedRow, Error, Hash, RefUpdateContext, Result};
use leep_derive::changeset_gc::RescueBy;
use leep_derive::Repo;
use tokio::sync::mpsc;

pub(crate) use leep_gitobj::{changeset_for, Prepared};
use leep_gitobj::{file_kind, tz_token};

use crate::{gerr, git_key, lookup_leep, GIT_TO_LEEP, LEEP_TO_GIT};

/// Commits decoded and with their blobs uploaded ahead of the changeset
/// writes. Bounds memory to this many slices of new blobs (below). A commit's blobs
/// are written a few at a time and their metadata in two batched queries
/// (`Repo::put_blobs`), so this many commits ahead stay well under the
/// metadata pool's 16 connections.
const COMMITS_AHEAD: usize = 16;
/// New blob bytes one commit holds before uploading them. A commit can add
/// thousands of files (Linux's first adds 187 MB in 17,000), so its blobs
/// are read and uploaded in slices of about this size: in-flight blob
/// memory stays near `COMMITS_AHEAD` times this.
const UPLOAD_SLICE_BYTES: usize = 8 << 20;
/// Commits read through one git repository handle before a fresh one
/// replaces it. A handle maps the pack files and keeps every page it
/// touched resident, and over a history the size of Linux's that is the
/// whole multi-gigabyte pack: page cache the kernel can reclaim, but
/// counted in the importer's resident memory.
const COMMITS_PER_HANDLE: usize = 20_000;
/// Changesets written per batch by default (ADR 0123): one transaction and
/// one pack of tree nodes for this many commits instead of one each. Memory
/// grows with the tree nodes the batch changes, a few directories a commit.
pub const DEFAULT_BATCH_COMMITS: usize = 512;

#[derive(Clone, Debug, Default)]
pub struct ImportOptions {
    /// Leep ref to fast-forward to the imported head.
    pub set_ref: Option<String>,
    /// Changesets written per batch; 0 means [`DEFAULT_BATCH_COMMITS`], 1
    /// writes each commit on its own.
    pub batch_commits: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ImportReport {
    pub commits_imported: usize,
    pub commits_skipped: usize,
    /// Of those skipped, the ones that had lost the map back to git.
    pub maps_completed: usize,
    pub blobs_uploaded: usize,
    /// Gitlinks added or changed, counted once per commit that did.
    pub submodules_skipped: usize,
    /// Distinct paths of those gitlinks, sorted; at most
    /// [`SUBMODULE_PATHS_KEPT`], the first seen in import order.
    pub submodule_paths: Vec<String>,
    /// Distinct gitlink paths beyond [`SUBMODULE_PATHS_KEPT`].
    pub submodule_paths_omitted: usize,
    pub head: Option<ChangesetId>,
}

/// How many submodule paths an [`ImportReport`] lists; a history with more
/// is unusual, and the warning only has to say where to look.
pub const SUBMODULE_PATHS_KEPT: usize = 1000;

impl ImportReport {
    /// What to tell the operator about the submodules an import dropped, or
    /// `None` if there were none. Leep stores no gitlinks, so an export of
    /// this history leaves them out and does not reproduce those commits.
    pub fn submodule_warning(&self) -> Option<String> {
        let distinct = self.submodule_paths.len() + self.submodule_paths_omitted;
        if self.submodules_skipped == 0 || distinct == 0 {
            return None;
        }
        let mut out = format!(
            "warning: {} not imported: Leep does not store git submodules, \
             so these gitlinks were dropped:\n",
            if distinct == 1 {
                "1 submodule path was".to_string()
            } else {
                format!("{distinct} submodule paths were")
            }
        );
        for p in &self.submodule_paths {
            out.push_str(&format!("  {p}\n"));
        }
        if self.submodule_paths_omitted > 0 {
            out.push_str(&format!("  and {} more\n", self.submodule_paths_omitted));
        }
        out.push_str(
            "warning: an export of this history (leep-git export, the git mirror) \
             will not contain them, so commits that had them will not come out \
             the same\n",
        );
        Some(out)
    }
}

type Entry = (EntryKind, ObjectId);

fn read_tree(g: &gix::Repository, id: ObjectId) -> Result<BTreeMap<String, Entry>> {
    let obj = g.find_object(id).map_err(gerr)?;
    let tree = obj.try_into_tree().map_err(gerr)?;
    let mut out = BTreeMap::new();
    for e in tree.decode().map_err(gerr)?.entries {
        let name = e
            .filename
            .to_str()
            .map_err(|_| Error::Invalid(format!("non-UTF-8 path in tree {id}")))?;
        out.insert(name.to_string(), (e.mode.kind(), e.oid.to_owned()));
    }
    Ok(out)
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

/// All files under a tree, as `(path, entry)`. Gitlinks are counted, not listed.
fn flatten(
    g: &gix::Repository,
    prefix: &str,
    tree: ObjectId,
    subs: &mut Vec<String>,
) -> Result<Vec<(String, Entry)>> {
    let mut out = Vec::new();
    let mut stack = vec![(prefix.to_string(), tree)];
    while let Some((p, t)) = stack.pop() {
        for (name, (k, oid)) in read_tree(g, t)? {
            match k {
                EntryKind::Tree => stack.push((join(&p, &name), oid)),
                EntryKind::Commit => subs.push(join(&p, &name)),
                _ => out.push((join(&p, &name), (k, oid))),
            }
        }
    }
    Ok(out)
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub(crate) fn prepare(ts: &gix::ThreadSafeRepository, id: ObjectId) -> Result<Prepared> {
    let g = ts.to_thread_local();
    let commit = g
        .find_object(id)
        .map_err(gerr)?
        .try_into_commit()
        .map_err(gerr)?;
    let c = commit.decode().map_err(gerr)?;
    let tree = c.tree();
    let parents: Vec<ObjectId> = c.parents().collect();
    let author = c.author().map_err(gerr)?;
    let committer = c.committer().map_err(gerr)?;
    let ident = |s: &gix::actor::SignatureRef<'_>| {
        format!("{} <{}>", s.name.to_str_lossy(), s.email.to_str_lossy())
    };
    let raw_ident = |s: &gix::actor::SignatureRef<'_>| {
        [
            s.name.as_ref(),
            b" <".as_slice(),
            s.email.as_ref(),
            b">".as_slice(),
        ]
        .concat()
    };
    let mut raw = BTreeMap::new();
    let mut keep = |key: &'static str, bytes: &[u8]| {
        if std::str::from_utf8(bytes).is_err() {
            raw.insert(key, b64(bytes).into());
        }
    };
    keep("author", &raw_ident(&author));
    keep("committer", &raw_ident(&committer));
    keep("message", c.message);
    if let Some(e) = c.encoding {
        keep("encoding", e);
    }
    let (atime, ctime) = (
        author.time().map_err(gerr)?,
        committer.time().map_err(gerr)?,
    );
    let message = c.message.to_str_lossy().into_owned();
    let encoding = c.encoding.map(|e| e.to_str_lossy().into_owned());
    let headers: Vec<(String, String)> = c
        .extra_headers
        .iter()
        .map(|(k, v)| (k.to_str_lossy().into_owned(), v.to_str_lossy().into_owned()))
        .collect();
    if c.extra_headers
        .iter()
        .any(|(k, v)| std::str::from_utf8(k).is_err() || std::str::from_utf8(v).is_err())
    {
        let pairs: Vec<_> = c
            .extra_headers
            .iter()
            .map(|(k, v)| [b64(k), b64(v)])
            .collect();
        raw.insert("headers", serde_json::json!(pairs));
    }

    let old_tree = match parents.first() {
        Some(p) => {
            let pc = g
                .find_object(*p)
                .map_err(gerr)?
                .try_into_commit()
                .map_err(gerr)?;
            Some(pc.tree_id().map_err(gerr)?.detach())
        }
        None => None,
    };

    let mut changes = Vec::new();
    let mut subs = Vec::new();
    let mut stack: Vec<(String, Option<ObjectId>, Option<ObjectId>)> =
        vec![(String::new(), old_tree, Some(tree))];
    while let Some((prefix, old, new)) = stack.pop() {
        if old == new {
            continue;
        }
        let olds = old
            .map(|t| read_tree(&g, t))
            .transpose()?
            .unwrap_or_default();
        let news = new
            .map(|t| read_tree(&g, t))
            .transpose()?
            .unwrap_or_default();
        let names: HashSet<&String> = olds.keys().chain(news.keys()).collect();
        for name in names {
            let path = join(&prefix, name);
            let (o, n) = (olds.get(name).copied(), news.get(name).copied());
            if o == n {
                continue;
            }
            let o_tree = o.filter(|e| e.0 == EntryKind::Tree).map(|e| e.1);
            let n_tree = n.filter(|e| e.0 == EntryKind::Tree).map(|e| e.1);
            if o_tree.is_some() && n_tree.is_some() {
                stack.push((path, o_tree, n_tree));
                continue;
            }
            if let Some(t) = o_tree {
                let mut ignored = Vec::new();
                for (p, _) in flatten(&g, &path, t, &mut ignored)? {
                    changes.push((p, None));
                }
            }
            if let Some(t) = n_tree {
                for (p, (k, oid)) in flatten(&g, &path, t, &mut subs)? {
                    changes.push((p, Some((file_kind(k).expect("flatten yields files"), oid))));
                }
            }
            if matches!(n, Some((EntryKind::Commit, _))) {
                subs.push(path.clone());
            }
            match (n, o) {
                (Some((k, oid)), _) if file_kind(k).is_some() => {
                    changes.push((path, Some((file_kind(k).expect("checked"), oid))));
                }
                // Replaced by a directory, a gitlink or nothing.
                (_, Some((k, _))) if file_kind(k).is_some() => changes.push((path, None)),
                _ => {}
            }
        }
    }
    Ok(Prepared {
        parents,
        author: ident(&author),
        author_tz: tz_token(author.time, atime.offset),
        time: atime.seconds,
        committer: ident(&committer),
        committer_time: ctime.seconds,
        committer_tz: tz_token(committer.time, ctime.offset),
        message,
        encoding,
        headers,
        raw,
        changes,
        submodules: subs,
    })
}

/// Decode and diff one commit on a blocking thread, then upload the blobs it
/// introduces that are not stored yet, a slice at a time.
async fn prepare_and_upload(
    repo: &Repo,
    ts: &gix::ThreadSafeRepository,
    cache: &Arc<Mutex<HashMap<ObjectId, (Hash, u64)>>>,
    oid: ObjectId,
) -> Result<(ObjectId, Prepared, usize)> {
    let (ts2, known) = (ts.clone(), cache.clone());
    let (p, wanted) = tokio::task::spawn_blocking(move || -> Result<_> {
        let p = prepare(&ts2, oid)?;
        let mut seen = HashSet::new();
        let mut wanted: Vec<(ObjectId, String)> = Vec::new();
        for (path, change) in &p.changes {
            if let Some((_, b)) = change {
                // One lookup per blob: copying the key set per commit cost
                // time and memory proportional to the whole repository.
                let stored = known.lock().unwrap().contains_key(b);
                if !stored && seen.insert(*b) {
                    wanted.push((*b, path.clone()));
                }
            }
        }
        Ok((p, wanted))
    })
    .await
    .map_err(|e| Error::Other(format!("prepare task: {e}")))??;
    let wanted = Arc::new(wanted);
    let mut next = 0;
    while next < wanted.len() {
        let (ts2, wanted2, from) = (ts.clone(), wanted.clone(), next);
        let (oids, data, to) = tokio::task::spawn_blocking(move || -> Result<_> {
            let g = ts2.to_thread_local();
            let (mut oids, mut data, mut bytes) = (Vec::new(), Vec::new(), 0);
            let mut i = from;
            while i < wanted2.len() && bytes < UPLOAD_SLICE_BYTES {
                let (b, path) = &wanted2[i];
                let blob = g.find_object(*b).map_err(gerr)?.detach().data;
                // Name the file, rather than fail on an anonymous blob. Earlier
                // slices of this commit may be stored already; nothing names
                // them, so GC collects them.
                if leep_core::hash::is_object_preimage(&blob) {
                    return Err(Error::Invalid(format!(
                        "commit {oid}: {path} starts with \"leep:\" and a \
                         NUL-terminated kind, which Leep reserves for its own \
                         objects and cannot store yet (ADR 0041)"
                    )));
                }
                bytes += blob.len();
                oids.push(*b);
                data.push(Bytes::from(blob));
                i += 1;
            }
            Ok((oids, data, i))
        })
        .await
        .map_err(|e| Error::Other(format!("prepare task: {e}")))??;
        next = to;
        let sizes: Vec<u64> = data.iter().map(|d| d.len() as u64).collect();
        let hashes = repo.put_blobs(data).await?;
        let mut cache = cache.lock().unwrap();
        for ((b, h), size) in oids.into_iter().zip(hashes).zip(sizes) {
            cache.insert(b, (h, size));
        }
    }
    Ok((oid, p, wanted.len()))
}

/// What [`check_map`] found for a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mapped {
    /// Not imported, or its changeset is gone: import it.
    No,
    /// Mapped both ways to a stored changeset.
    Whole,
    /// Its changeset is stored and the missing row was written now.
    Completed,
}

/// Whether `oid` is mapped to a stored changeset, completing its map if
/// half of it is missing.
///
/// Imports once wrote the two rows of a map apart, git-to-leep first. One
/// killed between them left a changeset that no root names (ADR 0059 root 5
/// is the other row), so a sweep may condemn or delete it. Stored, it keeps
/// its id and gets the missing row: importing it again could make another
/// changeset, if an older version encoded the commit differently, beside the
/// one refs name. Deleted, it is as good as never imported.
async fn check_map(repo: &Repo, oid: &ObjectId) -> Result<Mapped> {
    let meta = repo.meta();
    let Some(id) = lookup_leep(&**meta, oid).await? else {
        return Ok(Mapped::No);
    };
    let whole = meta.get_derived(LEEP_TO_GIT, &id.0).await?.is_some();
    if !whole {
        repo.rescue_changesets(&[id], RescueBy::Mirror).await?;
    }
    if meta.get_changeset(&id).await?.is_none() {
        return Ok(Mapped::No);
    }
    if whole {
        return Ok(Mapped::Whole);
    }
    meta.put_derived(LEEP_TO_GIT, &id.0, Bytes::copy_from_slice(oid.as_bytes()))
        .await?;
    Ok(Mapped::Completed)
}

/// What an import has to do.
#[derive(Default)]
struct Plan {
    /// Commits to import, parents first.
    order: Vec<ObjectId>,
    /// Mapped commits met on the way.
    skipped: usize,
    /// Those whose map was completed.
    completed: usize,
}

/// Walk from `head` to the commits already mapped. What lies behind one of
/// those needs no look: its changeset is a root, which keeps its ancestors.
async fn plan(repo: &Repo, ts: &gix::ThreadSafeRepository, head: ObjectId) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut seen = HashSet::new();
    let mut stack = vec![(head, false)];
    while let Some((oid, expanded)) = stack.pop() {
        if expanded {
            plan.order.push(oid);
            continue;
        }
        if !seen.insert(oid) {
            continue;
        }
        let mapped = check_map(repo, &oid).await?;
        if mapped != Mapped::No {
            plan.skipped += 1;
            plan.completed += usize::from(mapped == Mapped::Completed);
            continue;
        }
        stack.push((oid, true));
        let parents: Vec<ObjectId> = {
            let g = ts.to_thread_local();
            let c = g
                .find_object(oid)
                .map_err(gerr)?
                .try_into_commit()
                .map_err(gerr)?;
            let d = c.decode().map_err(gerr)?;
            d.parents().collect()
        };
        // Reversed so the first parent is emitted first.
        for p in parents.into_iter().rev() {
            stack.push((p, false));
        }
    }
    Ok(plan)
}

/// Import the commit DAG reachable from `rev`. Already-mapped commits are
/// skipped, so repeated runs only import what is new.
pub async fn import(
    repo: &Repo,
    git_dir: &Path,
    rev: &str,
    opts: &ImportOptions,
) -> Result<ImportReport> {
    let git = crate::open_git(git_dir)?;
    crate::refuse_shallow(&git, git_dir)?;
    let ts = git.into_sync();
    let head = {
        let g = ts.to_thread_local();
        let obj = g
            .rev_parse_single(rev)
            .map_err(gerr)?
            .object()
            .map_err(gerr)?;
        let id = obj.peel_to_commit().map_err(gerr)?.id;
        id
    };
    let Plan {
        order,
        skipped,
        completed,
    } = plan(repo, &ts, head).await?;
    let mut report = ImportReport {
        commits_skipped: skipped,
        maps_completed: completed,
        ..Default::default()
    };
    let meta = repo.meta();
    // Blobs already stored, by git id. Shared with the stage that uploads
    // ahead; a blob two in-flight commits both introduce may be uploaded
    // twice, which content addressing makes harmless.
    let blob_cache: Arc<Mutex<HashMap<ObjectId, (Hash, u64)>>> = Default::default();
    // Commits mapped in this run, so parents need no metadata lookup.
    let mut mapped: HashMap<ObjectId, ChangesetId> = HashMap::new();
    // Every distinct gitlink path dropped, to count those beyond the report's
    // list.
    let mut submodule_paths: HashSet<String> = HashSet::new();

    // Decoding, diffing and blob uploads run ahead of the changeset writes,
    // which must stay in parent-first order (`buffered` keeps it). They run
    // in tasks of their own: a future that is not polled while it holds a
    // pooled connection would starve the changeset writes.
    let (tx, mut rx) = mpsc::channel(COMMITS_AHEAD);
    drop(ts);
    let producer = {
        let (repo, cache, git_dir) = (repo.clone(), blob_cache.clone(), git_dir.to_path_buf());
        tokio::spawn(async move {
            // Each commit is its own task, so the uploads keep going while
            // this loop waits for room in the channel.
            let mut handle: Option<gix::ThreadSafeRepository> = None;
            let mut ahead = stream::iter(order.into_iter().enumerate())
                .map(|(n, oid)| {
                    if n % COMMITS_PER_HANDLE == 0 {
                        handle = None;
                    }
                    let ts = match &handle {
                        Some(ts) => ts.clone(),
                        None => match crate::open_git(&git_dir) {
                            Ok(g) => handle.insert(g.into_sync()).clone(),
                            Err(e) => return tokio::spawn(async move { Err(e) }),
                        },
                    };
                    let (repo, cache) = (repo.clone(), cache.clone());
                    tokio::spawn(async move { prepare_and_upload(&repo, &ts, &cache, oid).await })
                })
                .buffered(COMMITS_AHEAD);
            while let Some(r) = ahead.next().await {
                let r = r
                    .map_err(|e| Error::Other(format!("prepare task: {e}")))
                    .and_then(|r| r);
                let failed = r.is_err();
                if tx.send(r).await.is_err() || failed {
                    break;
                }
            }
        })
    };

    let batch_commits = match opts.batch_commits {
        0 => DEFAULT_BATCH_COMMITS,
        n => n,
    };
    let mut batch = repo.write_batch();
    while let Some(next) = rx.recv().await {
        let (oid, p, uploaded) = match next {
            Ok(n) => n,
            Err(e) => {
                // Keep what is staged: a rerun then starts after it.
                batch.flush().await?;
                return Err(e);
            }
        };
        report.blobs_uploaded += uploaded;
        let mut parents = Vec::new();
        for gp in &p.parents {
            let id = match mapped.get(gp) {
                Some(id) => *id,
                None => lookup_leep(&**meta, gp)
                    .await?
                    .ok_or_else(|| Error::Other(format!("parent {gp} of {oid} not imported")))?,
            };
            parents.push(id);
        }
        report.submodules_skipped += p.submodules.len();
        for path in &p.submodules {
            if submodule_paths.insert(path.clone()) {
                if report.submodule_paths.len() < SUBMODULE_PATHS_KEPT {
                    report.submodule_paths.push(path.clone());
                } else {
                    report.submodule_paths_omitted += 1;
                }
            }
        }
        let cs = {
            let cache = blob_cache.lock().unwrap();
            changeset_for(oid, p, parents, |blob| {
                cache
                    .get(blob)
                    .copied()
                    .ok_or_else(|| Error::Other(format!("blob {blob} of {oid} was not uploaded")))
            })?
        };
        // The mapping goes in the changeset's own write (its batch's, ADR
        // 0123), so it never names a changeset that is not stored; a crash
        // before it only means a rerun imports the batch again, to the same
        // ids.
        let cid = cs.id();
        let mapping = vec![
            DerivedRow::new(
                GIT_TO_LEEP,
                git_key(oid.as_bytes()),
                Bytes::copy_from_slice(cid.0.as_bytes()),
            ),
            DerivedRow::new(LEEP_TO_GIT, cid.0, Bytes::copy_from_slice(oid.as_bytes())),
        ];
        let id = batch.create_changeset_with_rows(cs, mapping).await?;
        mapped.insert(oid, id);
        report.commits_imported += 1;
        if batch.len() >= batch_commits {
            batch.flush().await?;
        }
    }
    batch.flush().await?;
    producer
        .await
        .map_err(|e| Error::Other(format!("prepare task: {e}")))?;

    let head_id = lookup_leep(&**meta, &head)
        .await?
        .ok_or_else(|| Error::Other("head not mapped after import".into()))?;
    report.head = Some(head_id);

    if let Some(name) = &opts.set_ref {
        let cur = meta.get_ref(name).await?;
        if cur != Some(head_id) {
            if let Some(c) = cur {
                if !repo.is_ancestor(c, head_id).await? {
                    return Err(Error::Invalid(format!(
                        "ref {name} at {c} is not an ancestor of {head_id}; refusing non-fast-forward"
                    )));
                }
            }
            // As every ref move does (ADR 0059), though its map is whole now;
            // the target may be a server copy the mirror pushed, whose chain
            // the move brings into the ref's scan window.
            repo.rescue_ref_target(head_id, cur, RescueBy::Ref).await?;
            if meta.get_changeset(&head_id).await?.is_none() {
                return Err(Error::Conflict(format!(
                    "changeset {head_id} was deleted while importing; run the import again"
                )));
            }
            let ctx = RefUpdateContext::new("import").message(format!("git {head}"));
            if !meta.cas_ref_logged(name, cur, Some(head_id), &ctx).await? {
                return Err(Error::Other(format!("ref {name} changed concurrently")));
            }
        }
    }
    report.submodule_paths.sort();
    Ok(report)
}
