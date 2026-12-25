//! `leep diff`.

use std::collections::HashMap;
use std::fs;

use clap::Args;
use leep_core::api::{DiffResponse, FileInfo, RenameEntry};
use leep_core::rename::RenameOptions;
use leep_core::{ChangesetId, FileKind};
use serde::Serialize;

use super::restore::{repo_spec, within};
use super::{print_json, Ctx, Remote};
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{
    file_diff, file_stat, rename_line, renamed_diff, renamed_patch, short, stat_text, stat_totals,
    FileStat,
};
use crate::patch::mode_of_kind;
use crate::state::normalize_prefix;
use crate::status::{read_content, status, working_renames, Change};
use crate::term;

/// git's `--stat` width off a terminal; kept fixed so the output does not
/// depend on where it is printed.
pub const STAT_WIDTH: usize = 80;

#[derive(Args, Debug, Default)]
pub struct DiffArgs {
    /// Nothing (working copy vs base), `REV` (that changeset's own change,
    /// against its first parent), `FROM TO` revisions, or `A...B` (what B
    /// changed since it forked from A: from their merge base to B; an
    /// empty side is `@`). Files and
    /// directories may follow, or stand alone, when none of them is also
    /// the name of a revision.
    #[arg(value_name = "REV | FROM TO | PATH")]
    pub revs: Vec<String>,
    /// Show a renamed file as a delete and an add.
    #[arg(long, conflicts_with = "find_renames")]
    pub no_renames: bool,
    /// Detect renames with at least N percent similarity (default 50).
    #[arg(
        short = 'M',
        long = "find-renames",
        value_name = "N",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "50",
        value_parser = clap::value_parser!(u8).range(0..=100),
    )]
    pub find_renames: Option<u8>,
    /// Print a per-file summary of lines added and removed, as `git diff
    /// --stat` does, instead of the patch.
    #[arg(long)]
    pub stat: bool,
    /// Carry binary files whole (git's `GIT binary patch`) and say each
    /// file's mode, so `leep apply` can take the patch.
    #[arg(long, conflicts_with = "stat")]
    pub binary: bool,
    /// Only this file or directory (relative to the current directory);
    /// repeat for more. Same as paths after `--`.
    #[arg(long = "path", value_name = "PATH")]
    pub path: Vec<String>,
    /// Only these files or directories: `leep diff REV -- PATH...`.
    #[arg(last = true, value_name = "PATH")]
    pub paths: Vec<String>,
}

impl DiffArgs {
    /// `None` when renames are off, else the similarity threshold to ask for.
    pub fn threshold(&self) -> Option<u8> {
        (!self.no_renames).then(|| {
            self.find_renames
                .unwrap_or(leep_core::rename::DEFAULT_THRESHOLD)
        })
    }
}

/// What `leep diff` shows: the patch or its stat, of the paths under the
/// filter.
#[derive(Clone, Debug, Default)]
pub struct View {
    pub threshold: Option<u8>,
    pub stat: bool,
    /// `--binary`: see [`Item::patch`].
    pub binary: bool,
    pub filter: PathFilter,
}

/// Repository paths a diff is limited to; empty is the whole tree. A spec
/// is a file or a directory, never a glob.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathFilter(pub Vec<String>);

impl PathFilter {
    /// Specs as the user gave them, relative to the current directory as
    /// `leep restore` takes them. `.` (or the root) means everything.
    pub fn from_args(ctx: &Ctx, raw: &[String]) -> Result<Self> {
        Self::collect(raw.iter().map(|p| repo_spec(ctx, p)))
    }

    /// Specs that are already repository paths (no working copy to be
    /// relative to).
    pub fn from_repo_paths(raw: &[String]) -> Result<Self> {
        Self::collect(raw.iter().map(|p| normalize_prefix(p)))
    }

    fn collect(specs: impl Iterator<Item = Result<String>>) -> Result<Self> {
        let mut specs: Vec<String> = specs.collect::<Result<_>>()?;
        if specs.iter().any(String::is_empty) {
            specs.clear();
        }
        specs.sort();
        specs.dedup();
        Ok(Self(specs))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn matches(&self, path: &str) -> bool {
        self.0.is_empty() || self.0.iter().any(|s| within(path, s))
    }

    /// The prefix the server can narrow the diff to: the one spec, else
    /// nothing (the filter is applied here).
    fn server_prefix(&self) -> Option<&str> {
        match self.0.as_slice() {
            [one] => Some(one.as_str()),
            _ => None,
        }
    }

    /// Keep the entries under the filter, and the renames with both ends
    /// under it: as with git, renames are looked for among the paths shown.
    pub fn apply(&self, mut resp: DiffResponse) -> DiffResponse {
        if self.is_empty() {
            return resp;
        }
        resp.entries.retain(|e| self.matches(e.path.as_str()));
        resp.renames
            .retain(|r| self.matches(r.from.as_str()) && self.matches(r.to.as_str()));
        resp
    }
}

impl View {
    /// `named` are the paths given among the revisions.
    fn new(ctx: &Ctx, args: &DiffArgs, named: &[String]) -> Result<Self> {
        let raw: Vec<String> = args
            .path
            .iter()
            .chain(&args.paths)
            .chain(named)
            .cloned()
            .collect();
        Ok(Self {
            threshold: args.threshold(),
            stat: args.stat,
            binary: args.binary,
            filter: PathFilter::from_args(ctx, &raw)?,
        })
    }
}

pub fn run(ctx: &Ctx, args: &DiffArgs) -> Result<i32> {
    let (revs, named) = revs_and_paths(ctx, args)?;
    let view = View::new(ctx, args, &named)?;
    match revs.as_slice() {
        [] => {
            for spec in view.filter.0.iter().filter(|s| !in_working_copy(ctx, s)) {
                eprintln!(
                    "note: the working copy has no {spec} (paths are relative to the \
                     current directory)"
                );
            }
            working_copy(ctx, &view)
        }
        [rev] => {
            if let (false, Some(hint)) = (ctx.json, one_revision_hint(&args.revs[0])) {
                eprintln!("{hint}");
            }
            changeset(&ctx.remote(), rev, &view)
        }
        [from, to] => revisions(&ctx.remote(), from, to, &view),
        _ => Err(CliError::user("diff takes at most two revisions")),
    }
}

/// Sort the bare arguments into revisions (as full ids) and paths, as git
/// does: revisions first, and whatever is no revision must be a path. A
/// name that is both is the revision; `--` is how to mean the path.
fn revs_and_paths(ctx: &Ctx, args: &DiffArgs) -> Result<(Vec<String>, Vec<String>)> {
    let r = ctx.remote();
    let (mut revs, mut paths) = (Vec::new(), Vec::new());
    for arg in &args.revs {
        let is_path = || repo_spec(ctx, arg).is_ok_and(|s| in_working_copy(ctx, &s));
        if !paths.is_empty() || revs.len() == 2 || only_a_path(arg) {
            if !is_path() {
                return Err(CliError::not_found(format!(
                    "{arg} is not a file or directory in the working copy"
                ))
                .with_hint(
                    "diff takes up to two revisions, then paths; `leep diff REV -- PATH` takes \
                     a path that only REV has",
                ));
            }
            paths.push(arg.clone());
            continue;
        }
        if let Some((from, to)) = fork_range(arg) {
            if revs.is_empty() {
                if let Some(pair) = since_fork(ctx, &r, from, to, &is_path)? {
                    revs.extend(pair);
                    continue;
                }
            }
            if is_path() {
                paths.push(arg.clone());
                continue;
            }
            return Err(
                CliError::user(format!("{arg}: `A...B` must be the only revision")).with_hint(
                    "`leep diff main...REF` shows what REF changed since it forked from main",
                ),
            );
        }
        match r.resolve(arg) {
            Ok(id) => {
                if arg != "@" && is_path() {
                    eprintln!(
                        "note: {arg} is a revision and a path; taking it as the revision \
                         (`leep diff -- {arg}` for the path)"
                    );
                }
                revs.push(id.to_string());
            }
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::User) && is_path() => {
                paths.push(arg.clone());
            }
            Err(e) => return Err(e),
        }
    }
    Ok((revs, paths))
}

/// `A...B` as git spells it: the two sides, an empty one meaning `@`. No
/// ref name holds `..`, so the spelling is never a revision of its own.
fn fork_range(arg: &str) -> Option<(&str, &str)> {
    let (from, to) = arg.split_once("...")?;
    (!from.contains("..") && !to.contains("..")).then_some((from, to))
}

/// The revisions of `A...B`: from the newest changeset both hold (the
/// server's merge base) to `B`, so the diff is what `B` changed since it
/// forked from `A`, whatever `A` took since. `None` when a side is not a
/// revision and the whole argument names a path.
fn since_fork(
    ctx: &Ctx,
    r: &Remote,
    from: &str,
    to: &str,
    is_path: &dyn Fn() -> bool,
) -> Result<Option<[String; 2]>> {
    let or_base = |x: &str| {
        if x.is_empty() {
            "@".to_string()
        } else {
            x.to_string()
        }
    };
    let (from, to) = (or_base(from), or_base(to));
    let (a, b) = match (r.resolve(&from), r.resolve(&to)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::User) && is_path() {
                return Ok(None);
            }
            return Err(e);
        }
    };
    let base = r.client.merge_base(&a, &b)?.base.ok_or_else(|| {
        CliError::user(format!("{from} and {to} share no history"))
            .with_hint(format!("`leep diff {from} {to}` compares their trees"))
    })?;
    if !ctx.json {
        eprintln!(
            "note: what {to} changed since it forked from {from}, at {}",
            short(base)
        );
    }
    Ok(Some([base.to_string(), b.to_string()]))
}

/// git users read `diff main` as "my work against main". Said for names
/// only: whoever gives an id, or `@`, means that changeset.
fn one_revision_hint(rev: &str) -> Option<String> {
    let (name, _) = leep_core::revision::split(rev);
    if name == "@" || leep_core::prefix::looks_like_prefix(name) {
        return None;
    }
    Some(format!(
        "note: this is what {rev} itself changed; `leep diff {rev} @` compares it with your base"
    ))
}

/// Spelled as no revision can be, so the server need not be asked.
fn only_a_path(arg: &str) -> bool {
    matches!(arg, "." | "..")
        || ["./", "../", "/"].iter().any(|p| arg.starts_with(p))
        || std::path::Path::new(arg).is_absolute()
}

/// Whether the repository path `spec` is on disk or, deleted there, in the
/// base.
fn in_working_copy(ctx: &Ctx, spec: &str) -> bool {
    spec.is_empty()
        || ctx
            .wc
            .abs_for_read(spec)
            .is_some_and(|a| fs::symlink_metadata(a).is_ok())
        || ctx.wc.state.files.keys().any(|p| within(p, spec))
}

type Content = Option<(Vec<u8>, FileKind)>;

fn side(c: &Content) -> Option<(&[u8], FileKind)> {
    c.as_ref().map(|(d, k)| (d.as_slice(), *k))
}

/// One file of a diff with both contents: the unit both the patch and the
/// stat are made from, so they always agree.
pub struct Item {
    pub path: String,
    /// The old path and similarity of a detected rename.
    pub from: Option<(String, u8)>,
    old: Content,
    new: Content,
}

impl Item {
    /// The patch block: a rename starts with its `renamed:` line.
    pub fn text(&self) -> String {
        match &self.from {
            Some((from, similarity)) => format!(
                "{}\n{}",
                rename_line(from, &self.path, *similarity),
                renamed_diff(from, &self.path, side(&self.old), side(&self.new))
            ),
            None => file_diff(&self.path, side(&self.old), side(&self.new)),
        }
    }

    /// With `binary`, the block `leep apply` takes whole: a `diff --git`
    /// line, the new or deleted file's mode, and binary content. With
    /// `headed` alone, the same header and binary files as `Binary files
    /// ... differ`.
    pub fn patch(&self, binary: bool, headed: bool) -> String {
        if !binary && !headed {
            return self.text();
        }
        let from = self.from.as_ref().map_or(self.path.as_str(), |(f, _)| f);
        // A rename's paths holding ` b/` cannot be split apart unquoted.
        let split = from != self.path && (from.contains(" b/") || self.path.contains(" b/"));
        let mut out = format!(
            "diff --git {} {}\n",
            crate::fmt::quote_if("a/", from, split),
            crate::fmt::quote_if("b/", &self.path, split)
        );
        if let Some((from, similarity)) = &self.from {
            out.push_str(&rename_line(from, &self.path, *similarity));
            out.push('\n');
        }
        match (&self.old, &self.new) {
            (None, Some((_, k))) => out.push_str(&format!("new file mode {}\n", mode_of_kind(*k))),
            (Some((_, k)), None) => {
                out.push_str(&format!("deleted file mode {}\n", mode_of_kind(*k)))
            }
            _ => {}
        }
        out.push_str(&renamed_patch(
            from,
            &self.path,
            side(&self.old),
            side(&self.new),
            binary,
            true,
        ));
        out
    }

    /// Whether the plain block cannot say this file's mode
    /// ([`crate::fmt::needs_header`]).
    fn needs_header(&self) -> bool {
        crate::fmt::needs_header(side(&self.old), side(&self.new))
    }

    pub fn stat(&self) -> FileStat {
        file_stat(
            &self.path,
            self.from.as_ref().map(|(f, _)| f.as_str()),
            side(&self.old),
            side(&self.new),
        )
    }
}

/// `--json --stat`: each file, then git's totals.
#[derive(Serialize)]
pub struct StatOut<'a> {
    pub files: &'a [FileStat],
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
}

impl<'a> StatOut<'a> {
    pub fn new(files: &'a [FileStat]) -> Self {
        let (files_changed, insertions, deletions) = stat_totals(files);
        Self {
            files,
            files_changed,
            insertions,
            deletions,
        }
    }
}

/// Print `items` as `view` asks: the patch, or with `--stat` git's stat
/// (as JSON when `json`). The caller prints the patch's own `--json`.
fn print_items(json: bool, items: &[Item], view: &View) -> Result<i32> {
    // Everything is read: a pager may stay open for hours, and must not keep
    // commands in this working copy waiting.
    crate::wc_lock::release();
    if view.stat {
        let stats: Vec<FileStat> = items.iter().map(Item::stat).collect();
        if json {
            print_json(&StatOut::new(&stats))?;
        } else if !stats.is_empty() {
            term::page(&stat_text(&stats, STAT_WIDTH), false)?;
        }
        return Ok(0);
    }
    let text: String = patch_text(items, view.binary);
    term::page(&term::diff(&text), false)?;
    Ok(0)
}

/// The patch of `items`: when one block needs git's header to say a mode
/// (an empty, executable or linked file added or deleted), every block has
/// one, so a block with no hunk does not take the next file's `---`.
fn patch_text(items: &[Item], binary: bool) -> String {
    let headed = binary || items.iter().any(Item::needs_header);
    items.iter().map(|i| i.patch(binary, headed)).collect()
}

fn working_copy(ctx: &Ctx, view: &View) -> Result<i32> {
    let (items, renames, not_utf8) = working_items(ctx, view.threshold, &view.filter)?;
    if let Some(line) = crate::status::not_utf8_line(&not_utf8, "the diff") {
        eprintln!("{line}");
    }
    if ctx.json && !view.stat {
        let text: String = patch_text(&items, view.binary);
        let mut v = serde_json::json!({ "diff": text, "renames": renames });
        if !not_utf8.is_empty() {
            v["not_utf8"] = serde_json::json!(not_utf8);
        }
        print_json(&v)?;
        return Ok(0);
    }
    print_items(ctx.json, &items, view)
}

/// Diff text of the working copy against its base, and the renames it
/// folded in (`None` threshold: renames off).
pub fn working_diff(ctx: &Ctx, threshold: Option<u8>) -> Result<(String, Vec<RenameEntry>)> {
    let (items, renames, _) = working_items(ctx, threshold, &PathFilter::default())?;
    Ok((items.iter().map(Item::text).collect(), renames))
}

/// The working copy's changes under `filter` as [`Item`]s, and the files
/// under it left out for names that are not UTF-8. Renames are paired
/// among the filtered paths only.
fn working_items(
    ctx: &Ctx,
    threshold: Option<u8>,
    filter: &PathFilter,
) -> Result<(Vec<Item>, Vec<RenameEntry>, Vec<String>)> {
    let mut st = status(&ctx.wc)?;
    st.entries.retain(|e| filter.matches(&e.path));
    let mut not_utf8 = std::mem::take(&mut st.not_utf8);
    // Their folders are UTF-8, so a filter by folder still sorts them.
    not_utf8.retain(|n| filter.matches(n.trim_end_matches('/')));
    let found = match threshold {
        Some(threshold) => working_renames(
            &ctx.wc,
            &st,
            RenameOptions {
                threshold,
                ..RenameOptions::default()
            },
            |h| ctx.cache.fetch(&ctx.client, h).ok(),
        ),
        None => Default::default(),
    };
    let moved_to: HashMap<&str, _> = found.renames.iter().map(|r| (r.to.as_str(), r)).collect();
    let moved_from: Vec<&str> = found.renames.iter().map(|r| r.from.as_str()).collect();
    let old_of = |path: &str| -> Result<Content> {
        match ctx.wc.state.files.get(path) {
            Some(f) => Ok(Some((ctx.cache.fetch(&ctx.client, &f.content)?, f.kind))),
            None => Ok(None),
        }
    };
    let mut items = Vec::new();
    for e in &st.entries {
        if moved_from.contains(&e.path.as_str()) && e.change == Change::Deleted {
            continue;
        }
        let new: Content = match (&e.now, e.change) {
            (Some(now), Change::Added | Change::Modified | Change::Conflicted) => {
                let abs = ctx.wc.abs_for_read(&e.path).ok_or_else(|| {
                    CliError::user(format!("{} is below a link to a folder", e.path))
                })?;
                Some((read_content(&abs, &fs::symlink_metadata(&abs)?)?, now.kind))
            }
            _ => None,
        };
        items.push(match moved_to.get(e.path.as_str()) {
            Some(r) if e.change == Change::Added => Item {
                path: e.path.clone(),
                from: Some((r.from.to_string(), r.similarity)),
                old: old_of(r.from.as_str())?,
                new,
            },
            _ => Item {
                path: e.path.clone(),
                from: None,
                old: old_of(&e.path)?,
                new,
            },
        });
    }
    Ok((items, found.renames, not_utf8))
}

fn revisions(r: &Remote, from: &str, to: &str, view: &View) -> Result<i32> {
    let from = r.resolve(from)?;
    let to = r.resolve(to)?;
    let resp = view_diff(r, Some(&from), &to, view)?;
    print_diff(r, &resp, view)
}

/// `leep diff REV`: what REV itself changed, as `leep diff REV^ REV` would
/// show it; a root changeset is diffed against the empty tree.
fn changeset(r: &Remote, rev: &str, view: &View) -> Result<i32> {
    let id = r.resolve(rev)?;
    let parent = r
        .cache
        .changeset(r.client, &id)?
        .changeset
        .parents
        .first()
        .copied();
    let resp = view_diff(r, parent.as_ref(), &id, view)?;
    print_diff(r, &resp, view)
}

/// The diff from `parent` (`None`: the empty tree) to `id`.
pub fn parent_diff(
    r: &Remote,
    parent: Option<&ChangesetId>,
    id: &ChangesetId,
    threshold: Option<u8>,
) -> Result<DiffResponse> {
    match threshold {
        Some(t) => r.client.diff_renames(parent, id, None, Some(t)),
        None => r.client.diff(parent, id, None),
    }
}

/// [`parent_diff`] under `view`'s filter: one spec narrows the server's
/// walk to it, several are applied to the whole diff here.
pub fn view_diff(
    r: &Remote,
    parent: Option<&ChangesetId>,
    id: &ChangesetId,
    view: &View,
) -> Result<DiffResponse> {
    let prefix = view.filter.server_prefix();
    let resp = match view.threshold {
        Some(t) => r.client.diff_renames(parent, id, prefix, Some(t))?,
        None => r.client.diff(parent, id, prefix)?,
    };
    Ok(view.filter.apply(resp))
}

fn print_diff(r: &Remote, resp: &DiffResponse, view: &View) -> Result<i32> {
    if r.json && !view.stat {
        print_json(resp)?;
        return Ok(0);
    }
    print_items(r.json, &diff_items(r, resp)?, view)
}

/// Ask the server for `FROM TO`; `None` threshold asks without renames.
pub fn revisions_diff(
    r: &Remote,
    from: &str,
    to: &str,
    threshold: Option<u8>,
) -> Result<DiffResponse> {
    let from = r.resolve(from)?;
    let to = r.resolve(to)?;
    parent_diff(r, Some(&from), &to, threshold)
}

/// The unified diff of every entry, fetching blobs through the cache.
pub fn diff_text(r: &Remote, resp: &DiffResponse) -> Result<String> {
    Ok(diff_items(r, resp)?.iter().map(Item::text).collect())
}

/// Every entry's [`Item`], fetching blobs through the cache.
pub fn diff_items(r: &Remote, resp: &DiffResponse) -> Result<Vec<Item>> {
    let fetch = |f: &Option<FileInfo>| -> Result<Content> {
        match f {
            Some(f) => Ok(Some((r.cache.fetch(r.client, &f.content)?, f.kind))),
            None => Ok(None),
        }
    };
    items(resp, fetch)
}

/// One item per diff entry. A rename replaces its delete and add: the item
/// sits at the new path and names the old one.
fn items(
    resp: &DiffResponse,
    mut fetch: impl FnMut(&Option<FileInfo>) -> Result<Content>,
) -> Result<Vec<Item>> {
    let moved_to: HashMap<&str, _> = resp.renames.iter().map(|r| (r.to.as_str(), r)).collect();
    let old_by_path: HashMap<&str, &Option<FileInfo>> = resp
        .renames
        .iter()
        .filter_map(|r| {
            let e = resp.entries.iter().find(|e| e.path == r.from)?;
            Some((r.to.as_str(), &e.old))
        })
        .collect();
    let moved_from: Vec<&str> = resp.renames.iter().map(|r| r.from.as_str()).collect();
    let mut out = Vec::new();
    for e in &resp.entries {
        let path = e.path.as_str();
        if e.new.is_none() && moved_from.contains(&path) {
            continue;
        }
        let new = fetch(&e.new)?;
        out.push(match (moved_to.get(path), old_by_path.get(path)) {
            (Some(r), Some(old)) if e.old.is_none() => Item {
                path: path.to_string(),
                from: Some((r.from.to_string(), r.similarity)),
                old: fetch(old)?,
                new,
            },
            _ => Item {
                path: path.to_string(),
                from: None,
                old: fetch(&e.old)?,
                new,
            },
        });
    }
    Ok(out)
}

/// One text block per diff entry, as [`diff_text`] joins them.
#[cfg(test)]
fn render(
    resp: &DiffResponse,
    fetch: impl FnMut(&Option<FileInfo>) -> Result<Content>,
) -> Result<Vec<String>> {
    Ok(items(resp, fetch)?.iter().map(Item::text).collect())
}

#[cfg(test)]
mod tests {
    use leep_core::api::{DiffEntry, RenameEntry};
    use leep_core::{Hash, RepoPath};

    use super::*;

    fn info(path: &str, body: &str, kind: FileKind) -> FileInfo {
        FileInfo {
            path: RepoPath::new(path).unwrap(),
            content: Hash::of_blob(body.as_bytes()),
            kind,
            size: body.len() as u64,
        }
    }

    fn entry(old: Option<FileInfo>, new: Option<FileInfo>) -> DiffEntry {
        let path = old.as_ref().or(new.as_ref()).unwrap().path.clone();
        DiffEntry { path, old, new }
    }

    fn fetch_from(bodies: &[&str]) -> impl FnMut(&Option<FileInfo>) -> Result<Content> {
        let map: HashMap<Hash, Vec<u8>> = bodies
            .iter()
            .map(|b| (Hash::of_blob(b.as_bytes()), b.as_bytes().to_vec()))
            .collect();
        move |f| Ok(f.as_ref().map(|f| (map[&f.content].clone(), f.kind)))
    }

    #[test]
    fn renames_replace_their_delete_and_add() {
        let resp = DiffResponse {
            entries: vec![
                entry(Some(info("a.txt", "x\ny\n", FileKind::Regular)), None),
                entry(None, Some(info("b.txt", "x\ny\nz\n", FileKind::Regular))),
                entry(Some(info("c", "1\n", FileKind::Regular)), None),
                entry(None, Some(info("d", "1\n", FileKind::Regular))),
                entry(None, Some(info("e", "e\n", FileKind::Regular))),
            ],
            renames: vec![
                RenameEntry {
                    from: RepoPath::new("a.txt").unwrap(),
                    to: RepoPath::new("b.txt").unwrap(),
                    similarity: 80,
                    exact: false,
                },
                RenameEntry {
                    from: RepoPath::new("c").unwrap(),
                    to: RepoPath::new("d").unwrap(),
                    similarity: 100,
                    exact: true,
                },
            ],
            renames_truncated: false,
            next: None,
        };
        let blocks = render(&resp, fetch_from(&["x\ny\n", "x\ny\nz\n", "1\n", "e\n"])).unwrap();
        assert_eq!(blocks.len(), 3);
        assert!(blocks[0].starts_with("renamed: a.txt -> b.txt (80%)\n"));
        assert!(blocks[0].contains("--- a/a.txt\n+++ b/b.txt\n") && blocks[0].contains("+z"));
        assert_eq!(blocks[1], "renamed: c -> d (100%)\n");
        assert!(blocks[2].contains("--- /dev/null") && blocks[2].contains("+e"));
    }

    #[test]
    fn without_renames_the_entries_print_as_before() {
        let resp = DiffResponse {
            entries: vec![
                entry(Some(info("a", "1\n", FileKind::Regular)), None),
                entry(None, Some(info("b", "1\n", FileKind::Regular))),
            ],
            ..Default::default()
        };
        let blocks = render(&resp, fetch_from(&["1\n"])).unwrap();
        assert!(blocks[0].contains("+++ /dev/null") && blocks[0].contains("-1"));
        assert!(blocks[1].contains("--- /dev/null") && blocks[1].contains("+1"));
    }

    fn renamed_response() -> DiffResponse {
        DiffResponse {
            entries: vec![
                entry(Some(info("docs/a.md", "x\ny\n", FileKind::Regular)), None),
                entry(
                    None,
                    Some(info("docs/b.md", "x\ny\nz\n", FileKind::Regular)),
                ),
                entry(Some(info("old/c", "1\n", FileKind::Regular)), None),
                entry(None, Some(info("src/c", "1\n", FileKind::Regular))),
                entry(None, Some(info("src/e", "e\n", FileKind::Regular))),
            ],
            renames: vec![
                RenameEntry {
                    from: RepoPath::new("docs/a.md").unwrap(),
                    to: RepoPath::new("docs/b.md").unwrap(),
                    similarity: 80,
                    exact: false,
                },
                RenameEntry {
                    from: RepoPath::new("old/c").unwrap(),
                    to: RepoPath::new("src/c").unwrap(),
                    similarity: 100,
                    exact: true,
                },
            ],
            renames_truncated: false,
            next: None,
        }
    }

    const BODIES: [&str; 4] = ["x\ny\n", "x\ny\nz\n", "1\n", "e\n"];

    #[test]
    fn stat_and_patch_come_from_the_same_items() {
        let items = items(&renamed_response(), fetch_from(&BODIES)).unwrap();
        let stats: Vec<FileStat> = items.iter().map(Item::stat).collect();
        let shown: Vec<(&str, Option<&str>, Option<usize>)> = stats
            .iter()
            .map(|s| (s.path.as_str(), s.from.as_deref(), s.added))
            .collect();
        assert_eq!(
            shown,
            [
                ("docs/b.md", Some("docs/a.md"), Some(1)),
                ("src/c", Some("old/c"), Some(0)),
                ("src/e", None, Some(1)),
            ]
        );
        let text = stat_text(&stats, STAT_WIDTH);
        assert!(text.contains(" docs/{a.md => b.md} | 1 +\n"), "{text}");
        assert!(text.contains(" {old => src}/c      | 0\n"), "{text}");
        assert!(
            text.ends_with(" 3 files changed, 2 insertions(+)\n"),
            "{text}"
        );
    }

    #[test]
    fn a_filter_keeps_renames_only_with_both_ends_inside() {
        let filter = PathFilter::from_repo_paths(&["src".into(), "./docs/".into()]).unwrap();
        assert_eq!(filter.0, ["docs", "src"]);
        assert!(filter.matches("src/c") && !filter.matches("srcx/c") && !filter.matches("old/c"));
        let resp = filter.apply(renamed_response());
        let paths: Vec<&str> = resp.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["docs/a.md", "docs/b.md", "src/c", "src/e"]);
        assert_eq!(resp.renames.len(), 1);
        // old/c is outside, so src/c shows as an added file.
        let blocks = render(&resp, fetch_from(&BODIES)).unwrap();
        assert!(blocks[0].starts_with("renamed: docs/a.md -> docs/b.md (80%)\n"));
        assert!(
            blocks[1].contains("--- /dev/null\n+++ b/src/c\n"),
            "{}",
            blocks[1]
        );
    }

    #[test]
    fn the_root_or_no_paths_means_everything() {
        for raw in [
            vec![],
            vec![".".to_string()],
            vec!["src".into(), "/".into()],
        ] {
            let filter = PathFilter::from_repo_paths(&raw).unwrap();
            assert!(
                filter.is_empty() && filter.server_prefix().is_none(),
                "{raw:?}"
            );
            assert_eq!(filter.apply(renamed_response()), renamed_response());
        }
        let one = PathFilter::from_repo_paths(&["src/".into()]).unwrap();
        assert_eq!(one.server_prefix(), Some("src"));
        assert!(PathFilter::from_repo_paths(&["../x".into()]).is_err());
    }

    #[test]
    fn stat_and_path_parse_with_revisions() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            diff: DiffArgs,
        }
        let c = Cli::parse_from(["leep", "--stat", "a", "b", "--path", "x", "--", "y", "z"]);
        assert!(c.diff.stat);
        assert_eq!(c.diff.revs, ["a", "b"]);
        assert_eq!(c.diff.path, ["x"]);
        assert_eq!(c.diff.paths, ["y", "z"]);
        let c = Cli::parse_from(["leep", "HEAD", "--", "--stat"]);
        assert!(!c.diff.stat, "after -- everything is a path");
        assert_eq!(c.diff.paths, ["--stat"]);
    }
}
