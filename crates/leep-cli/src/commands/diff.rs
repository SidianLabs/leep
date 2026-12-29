//! `leep diff`.

use std::collections::HashMap;
use std::fs;

use clap::Args;
use leep_core::api::{DiffResponse, FileInfo, RenameEntry};
use leep_core::rename::RenameOptions;
use leep_core::{ChangesetId, FileKind};
use serde::Serialize;

use super::diff_functions::{file_text, files_items, items_text, FileItems};
use super::restore::{repo_spec, within};
use super::{print_json, Ctx, Remote};
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{file_stat, git_block, short, stat_text, stat_totals, FileStat};
use crate::materialize::{fetch_into, name_failed_file};
use crate::source_items;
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
    /// With `--json`, add the patch text as `patch`. Without it a
    /// revision's JSON is the server's answer alone, which downloads no
    /// file; for the working copy, `patch` is the text `diff` holds.
    #[arg(short = 'p', long, conflicts_with = "stat")]
    pub patch: bool,
    /// List the items (functions, impl blocks, types) each file's changed
    /// lines fall in, instead of the patch; with `--stat`, under each
    /// file's line; with `--json`, as `functions`. Rust only: other files
    /// say `unknown` (ADR 0143).
    #[arg(long)]
    pub functions: bool,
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
    /// `--patch`: the text in the JSON too.
    pub patch: bool,
    /// `--functions`: the items the changed lines fall in.
    pub functions: bool,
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
            patch: args.patch,
            functions: args.functions,
            filter: PathFilter::from_args(ctx, &raw)?,
        })
    }
}

pub fn run(ctx: &Ctx, args: &DiffArgs) -> Result<i32> {
    if args.binary && args.functions && !args.patch {
        return Err(CliError::user(
            "--binary changes the patch, which --functions prints in place of; \
             add --json --patch to have both",
        ));
    }
    if args.patch && args.functions && !ctx.json {
        return Err(CliError::user(
            "--functions prints the items in place of the patch; \
             add --json to have both, as `patch` and `functions`",
        ));
    }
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
            if !ctx.json {
                // Part of the open merge or pick, though not on disk.
                for line in super::status::outside_lines(&ctx.wc.state) {
                    eprintln!("{line}");
                }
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
    /// Both sides hold the same bytes (a change of mode only, an exact
    /// rename), whether or not they were read.
    unchanged: bool,
}

/// Whether both sides are there with the same bytes, read.
fn same(old: &Content, new: &Content) -> bool {
    matches!((old, new), (Some((o, _)), Some((n, _))) if o == n)
}

impl Item {
    /// The block as `git diff` prints it ([`git_block`]).
    pub fn text(&self) -> String {
        // Only `--binary` can fail.
        self.patch(false).unwrap_or_default()
    }

    /// [`Item::text`], and with `binary` the ids in full and binary content
    /// whole (`GIT binary patch`), as `git diff --binary` prints them.
    pub fn patch(&self, binary: bool) -> Result<String> {
        let (from, similarity) = match &self.from {
            Some((f, s)) => (f.as_str(), Some(*s)),
            None => (self.path.as_str(), None),
        };
        git_block(
            from,
            &self.path,
            side(&self.old),
            side(&self.new),
            similarity,
            binary,
        )
        .map_err(|e| CliError::user(format!("{}: {e}", crate::fmt::one_line(&self.path))))
    }

    /// The old side's bytes: `None` for a file added.
    pub fn old_bytes(&self) -> Option<&[u8]> {
        side(&self.old).map(|(d, _)| d)
    }

    /// The new side's bytes: `None` for a file deleted.
    pub fn new_bytes(&self) -> Option<&[u8]> {
        side(&self.new).map(|(d, _)| d)
    }

    /// The kind of each side, where it is there.
    pub fn kinds(&self) -> (Option<FileKind>, Option<FileKind>) {
        (
            self.old.as_ref().map(|(_, k)| *k),
            self.new.as_ref().map(|(_, k)| *k),
        )
    }

    /// See [`Item::unchanged`].
    pub fn unchanged(&self) -> bool {
        self.unchanged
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

/// Each item's line of git's stat, in order.
pub fn file_stats(items: &[Item]) -> Vec<FileStat> {
    items.iter().map(Item::stat).collect()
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
    let functions = || -> Vec<FileItems> { files_items(items) };
    if view.stat {
        let stats = file_stats(items);
        if json {
            let mut v = serde_json::to_value(StatOut::new(&stats))?;
            if view.functions {
                v["functions"] = serde_json::to_value(functions())?;
            }
            print_json(&v)?;
        } else if !stats.is_empty() {
            let text = stat_text(&stats, STAT_WIDTH);
            let text = match view.functions {
                true => stat_with_items(&text, &functions()),
                false => text,
            };
            term::page(&text, false)?;
        }
        return Ok(0);
    }
    // Text only: `--json --functions` is printed by the caller.
    if view.functions {
        let text: String = functions().iter().map(file_text).collect();
        if !text.is_empty() {
            term::page(&text, false)?;
        }
        return Ok(0);
    }
    let text = patch_text(items, view.binary)?;
    term::page(&term::diff(&text), false)?;
    Ok(0)
}

/// git's stat with each file's items under its line ([`items_text`]); the
/// stat has one line per file, in order, then the totals.
fn stat_with_items(stat: &str, files: &[FileItems]) -> String {
    let mut out = String::new();
    for (k, line) in stat.lines().enumerate() {
        out.push_str(line);
        out.push('\n');
        if let Some(f) = files.get(k) {
            out.push_str(&items_text(f));
        }
    }
    out
}

/// Least content worth a second thread in [`patch_text`]: about 10 ms of
/// work.
const PARALLEL_PATCH_BYTES: usize = 1 << 20;

/// Threads for a list of `n` files, the calling one among them.
pub(super) fn threads_for(n: usize) -> usize {
    std::thread::available_parallelism()
        .map_or(1, |cores| cores.get())
        .min(8)
        .min(n)
}

/// Stack of a thread of [`map_in_order`]: what the main thread has on
/// Linux and macOS, so a file does as well on one as on the other.
const THREAD_STACK: usize = 8 << 20;

/// `f` of every item, in the items' order, on up to `threads` threads. The
/// calling thread is one of them, so a thread the system refuses (a
/// container at its limit of processes) only leaves more to the others.
pub(super) fn map_in_order<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    map_with_stack(items, threads, THREAD_STACK, f)
}

fn map_with_stack<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    stack: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<Option<R>>> = Mutex::new(items.iter().map(|_| None).collect());
    let work = || loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        let Some(item) = items.get(i) else { break };
        let out = f(item);
        done.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(out);
    };
    std::thread::scope(|s| {
        for _ in 1..threads {
            let thread = std::thread::Builder::new().stack_size(stack);
            if thread.spawn_scoped(s, work).is_err() {
                break;
            }
        }
        work();
    });
    done.into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .flatten()
        .collect()
}

/// The patch of `items`, as `git diff` prints it. The git ids of its
/// `index` lines hash both sides whole, much of the cost of a large diff,
/// so its files are spread over the cores. The error is the earliest
/// file's.
pub fn patch_text(items: &[Item], binary: bool) -> Result<String> {
    let len = |b: Option<&[u8]>| b.map_or(0, <[u8]>::len);
    let bytes: usize = items
        .iter()
        .map(|i| len(i.old_bytes()) + len(i.new_bytes()))
        .sum();
    let threads = threads_for(items.len());
    if threads <= 1 || bytes < PARALLEL_PATCH_BYTES {
        return items.iter().map(|i| i.patch(binary)).collect();
    }
    map_in_order(items, threads, |i| i.patch(binary))
        .into_iter()
        .collect()
}

fn working_copy(ctx: &Ctx, view: &View) -> Result<i32> {
    let (items, renames, not_utf8) = working_items(ctx, view.threshold, &view.filter, true)?;
    if let Some(line) = crate::status::not_utf8_line(&not_utf8, "the diff") {
        eprintln!("{line}");
    }
    if ctx.json && !view.stat {
        let text = patch_text(&items, view.binary)?;
        let mut v = serde_json::json!({ "diff": text, "renames": renames });
        if view.patch {
            v["patch"] = v["diff"].clone();
        }
        if view.functions {
            let files: Vec<FileItems> = files_items(&items);
            v["functions"] = serde_json::to_value(files)?;
        }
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
    let (items, renames, _) = working_items(ctx, threshold, &PathFilter::default(), false)?;
    Ok((items.iter().map(Item::text).collect(), renames))
}

/// The base's side of a working copy entry, before its content is read.
enum Old {
    Absent,
    /// The same bytes as on disk, of this kind.
    Same(Vec<u8>, FileKind),
    /// The base's content, to download, at this path.
    Base(String, leep_core::Hash, FileKind),
}

/// A working copy entry read before any download: its path, where it came
/// from (path and similarity) when renamed, its base side and its content.
type Row = (String, Option<(String, u8)>, Old, Content);

/// The working copy's changes under `filter` as [`Item`]s, and the files
/// under it left out for names that are not UTF-8. Renames are paired
/// among the filtered paths only. Everything is read from the disk and the
/// state first; then, for `leep diff` (`release`), the working copy's lock
/// is given up, so a download waiting out an outage keeps no command there
/// waiting; then the base's content missing from the cache is downloaded,
/// all at once on one outage clock ([`fetch_into`]). The rename search
/// before that still reads base files under the lock, one try each.
fn working_items(
    ctx: &Ctx,
    threshold: Option<u8>,
    filter: &PathFilter,
    release: bool,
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
    // The base's content, unless the block does not print it: the same
    // bytes as on disk (an exact rename, a change of mode only) are not
    // downloaded, unless a file became a link or a link a file.
    let old_of = |path: &str, new: &Content, now: Option<leep_core::Hash>| -> Old {
        let Some(f) = ctx.wc.state.files.get(path) else {
            return Old::Absent;
        };
        if let Some((bytes, kind)) = new {
            let link = |k: FileKind| k == FileKind::Symlink;
            if now == Some(f.content) && link(*kind) == link(f.kind) {
                return Old::Same(bytes.clone(), f.kind);
            }
        }
        Old::Base(path.to_string(), f.content, f.kind)
    };
    let mut rows: Vec<Row> = Vec::new();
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
        let now = e.now.as_ref().map(|n| n.content);
        rows.push(match moved_to.get(e.path.as_str()) {
            Some(r) if e.change == Change::Added => {
                let old = old_of(r.from.as_str(), &new, now);
                let from = Some((r.from.to_string(), r.similarity));
                (e.path.clone(), from, old, new)
            }
            _ => (e.path.clone(), None, old_of(&e.path, &new, now), new),
        });
    }
    if release {
        crate::wc_lock::release();
    }
    let base: Vec<(&str, leep_core::Hash)> = rows
        .iter()
        .filter_map(|(_, _, old, _)| match old {
            Old::Base(path, h, _) => Some((path.as_str(), *h)),
            _ => None,
        })
        .collect();
    bring(&ctx.cache, &ctx.client, &base)?;
    let mut items = Vec::with_capacity(rows.len());
    for (path, from, old, new) in rows {
        let old = match old {
            Old::Absent => None,
            Old::Same(bytes, kind) => Some((bytes, kind)),
            Old::Base(_, h, kind) => Some((ctx.cache.fetch(&ctx.client, &h)?, kind)),
        };
        items.push(Item {
            path,
            from,
            unchanged: same(&old, &new),
            old,
            new,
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
    // The revisions are resolved and nothing else here reads the working
    // copy: a download waiting out an outage must not hold its commands up.
    crate::wc_lock::release();
    if r.json && !view.stat {
        if view.patch || view.functions {
            let mut v = serde_json::to_value(resp)?;
            let items = match view.patch {
                true => diff_items(r, resp)?,
                false => function_items(r, resp)?,
            };
            if view.patch {
                v["patch"] = serde_json::Value::String(patch_text(&items, view.binary)?);
            }
            if view.functions {
                let files: Vec<FileItems> = files_items(&items);
                v["functions"] = serde_json::to_value(files)?;
            }
            print_json(&v)?;
        } else {
            print_json(resp)?;
        }
        return Ok(0);
    }
    let items = match (view.functions, view.stat) {
        (true, false) => function_items(r, resp)?,
        _ => diff_items(r, resp)?,
    };
    print_items(r.json, &items, view)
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
    patch_text(&diff_items(r, resp)?, false)
}

/// Every entry's [`Item`] ([`read_items`]).
pub fn diff_items(r: &Remote, resp: &DiffResponse) -> Result<Vec<Item>> {
    read_items(r, resp, |_| true)
}

/// Download what the cache lacks of `files` (path and content), naming the
/// file that could not be. A diff only reads, so a cache that cannot be
/// written does not fail it: [`crate::cache::Cache::fetch`] then reads each
/// file from the server.
fn bring(
    cache: &crate::cache::Cache,
    client: &crate::client::Client,
    files: &[(&str, leep_core::Hash)],
) -> Result<()> {
    let blobs = files.iter().map(|(_, h)| (*h, 0));
    match fetch_into(cache, client, blobs, &|| {}) {
        Err(e) if e.is_cache_write() => Ok(()),
        r => name_failed_file(r, files.iter().copied()),
    }
}

/// The entries' [`Item`]s, the `wanted` sides they print read and any
/// other left empty. What is not in the cache is downloaded first, all of
/// it at once with a checkout's tries and outage clock ([`fetch_into`]),
/// so a server that is away costs one wait, not one per file, and the
/// error names the file that could not be read.
fn read_items(
    r: &Remote,
    resp: &DiffResponse,
    wanted: impl Fn(&FileInfo) -> bool,
) -> Result<Vec<Item>> {
    let pending = pending(resp);
    let files: Vec<(&str, leep_core::Hash)> = pending
        .iter()
        .filter(|p| p.prints_content())
        .flat_map(|p| [p.old, p.new])
        .flatten()
        .filter(|f| wanted(f))
        .map(|f| (f.path.as_str(), f.content))
        .collect();
    bring(r.cache, r.client, &files)?;
    items(resp, |f| match wanted(f) {
        true => r.cache.fetch(r.client, &f.content),
        false => Ok(Vec::new()),
    })
}

/// One file of a revision diff before its content is read. A rename's
/// delete and add are one, at the new path, naming the old one. Callers
/// that cap what they print (the MCP `leep_diff` tool) see the sizes
/// first and read only what they print.
pub struct Pending<'a> {
    pub path: &'a str,
    /// The old path and similarity of a detected rename.
    pub from: Option<(&'a str, u8)>,
    pub old: &'a Option<FileInfo>,
    pub new: &'a Option<FileInfo>,
}

impl Pending<'_> {
    /// Whether the block prints content. An exact rename or a change of
    /// mode only prints none, so none is downloaded; a file and a link
    /// holding the same bytes print as a delete and an add, with both.
    pub fn prints_content(&self) -> bool {
        !matches!((self.old, self.new), (Some(o), Some(n))
            if o.content == n.content
                && (o.kind == FileKind::Symlink) == (n.kind == FileKind::Symlink))
    }

    /// The [`Item`], reading content with `fetch` only where it prints.
    pub fn item<E>(
        &self,
        mut fetch: impl FnMut(&FileInfo) -> std::result::Result<Vec<u8>, E>,
    ) -> std::result::Result<Item, E> {
        let read = self.prints_content();
        let mut side = |f: &Option<FileInfo>| -> std::result::Result<Content, E> {
            Ok(match f {
                Some(f) if read => Some((fetch(f)?, f.kind)),
                Some(f) => Some((Vec::new(), f.kind)),
                None => None,
            })
        };
        Ok(Item {
            path: self.path.to_string(),
            from: self.from.map(|(f, s)| (f.to_string(), s)),
            old: side(self.old)?,
            new: side(self.new)?,
            unchanged: !read,
        })
    }
}

/// [`diff_items`] for `--functions` alone: only files it can read are
/// downloaded; any other's sides are left empty, and it says `unknown`
/// for them without looking.
fn function_items(r: &Remote, resp: &DiffResponse) -> Result<Vec<Item>> {
    read_items(r, resp, |f| source_items::known_language(f.path.as_str()))
}

/// The files of `resp` in order, a rename's delete and add made one.
pub fn pending(resp: &DiffResponse) -> Vec<Pending<'_>> {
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
        out.push(match (moved_to.get(path), old_by_path.get(path)) {
            (Some(r), Some(old)) if e.old.is_none() => Pending {
                path,
                from: Some((r.from.as_str(), r.similarity)),
                old,
                new: &e.new,
            },
            _ => Pending {
                path,
                from: None,
                old: &e.old,
                new: &e.new,
            },
        });
    }
    out
}

/// One item per diff entry ([`pending`]).
fn items(
    resp: &DiffResponse,
    mut fetch: impl FnMut(&FileInfo) -> Result<Vec<u8>>,
) -> Result<Vec<Item>> {
    pending(resp).iter().map(|p| p.item(&mut fetch)).collect()
}

/// One text block per diff entry, as [`diff_text`] joins them.
#[cfg(test)]
fn render(
    resp: &DiffResponse,
    fetch: impl FnMut(&FileInfo) -> Result<Vec<u8>>,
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

    fn fetch_from(bodies: &[&str]) -> impl FnMut(&FileInfo) -> Result<Vec<u8>> {
        let map: HashMap<Hash, Vec<u8>> = bodies
            .iter()
            .map(|b| (Hash::of_blob(b.as_bytes()), b.as_bytes().to_vec()))
            .collect();
        move |f| Ok(map[&f.content].clone())
    }

    /// A patch large enough for several threads is the files' patches in
    /// order, whichever is done first.
    #[test]
    fn a_large_patch_keeps_its_files_in_order() {
        let items: Vec<Item> = (0..64)
            .map(|i| {
                // The first files are the largest, so later ones end first.
                let body = format!("line of file {i}\n").repeat((64 - i) * 100);
                Item {
                    path: format!("f{i:02}"),
                    from: None,
                    old: Some((body.clone().into_bytes(), FileKind::Regular)),
                    new: Some((format!("{body}more\n").into_bytes(), FileKind::Regular)),
                    unchanged: false,
                }
            })
            .collect();
        let len = |c: &Content| c.as_ref().map_or(0, |(d, _)| d.len());
        let bytes: usize = items.iter().map(|i| len(&i.old) + len(&i.new)).sum();
        assert!(bytes >= PARALLEL_PATCH_BYTES, "{bytes}");
        for binary in [false, true] {
            let one_by_one: String = items.iter().map(|i| i.patch(binary).unwrap()).collect();
            assert_eq!(patch_text(&items, binary).unwrap(), one_by_one);
        }
    }

    /// The earliest file's error is the one returned, also when a later
    /// file's comes first.
    #[test]
    fn the_error_is_the_earliest_files() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let files: Vec<usize> = (0..64).collect();
        let later = AtomicBool::new(false);
        let out: Result<String> = map_in_order(&files, 2, |&i| {
            // File 5 ends after file 40, which another thread reaches.
            let started = std::time::Instant::now();
            while i == 5 && !later.load(Ordering::SeqCst) && started.elapsed().as_secs() < 10 {
                std::thread::yield_now();
            }
            if i == 40 {
                later.store(true, Ordering::SeqCst);
            }
            match i {
                5 | 40 => Err(CliError::user(format!("file {i}"))),
                _ => Ok(String::new()),
            }
        })
        .into_iter()
        .collect();
        assert_eq!(out.unwrap_err().to_string(), "file 5");
        assert!(later.into_inner());
    }

    /// Without any further thread, as in a container at its limit of
    /// processes, the calling thread does all of it. No system gives a
    /// thread this much stack.
    #[test]
    fn a_refused_thread_is_done_without() {
        let stack = isize::MAX as usize / 2 + 1;
        let refused = std::thread::Builder::new().stack_size(stack).spawn(|| ());
        assert!(refused.is_err());
        let me = std::thread::current().id();
        let files: Vec<usize> = (0..64).collect();
        let out = map_with_stack(&files, 8, stack, |&i| (i, std::thread::current().id()));
        assert_eq!(out, files.iter().map(|&i| (i, me)).collect::<Vec<_>>());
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
        // "1\n" is left out of what can be fetched: the exact rename
        // prints no content, so it must not download any.
        let blocks = render(&resp, fetch_from(&["x\ny\n", "x\ny\nz\n", "e\n"])).unwrap();
        assert_eq!(blocks.len(), 3);
        assert!(
            blocks[0].starts_with(
                "diff --git a/a.txt b/b.txt\nsimilarity index 80%\nrename from a.txt\n\
                 rename to b.txt\nindex "
            ),
            "{}",
            blocks[0]
        );
        assert!(blocks[0].contains("--- a/a.txt\n+++ b/b.txt\n") && blocks[0].contains("+z"));
        assert_eq!(
            blocks[1],
            "diff --git a/c b/d\nsimilarity index 100%\nrename from c\nrename to d\n"
        );
        assert!(blocks[2].contains("--- /dev/null") && blocks[2].contains("+e"));
    }

    /// What the MCP tool relies on to read only what it prints.
    #[test]
    fn pending_reads_content_only_where_the_block_prints_it() {
        let resp = DiffResponse {
            entries: vec![
                entry(
                    Some(info("link", "same\n", FileKind::Regular)),
                    Some(info("link", "same\n", FileKind::Symlink)),
                ),
                entry(
                    Some(info("mode", "same\n", FileKind::Regular)),
                    Some(info("mode", "same\n", FileKind::Executable)),
                ),
                entry(None, Some(info("new", "same\n", FileKind::Regular))),
                entry(Some(info("old", "same\n", FileKind::Regular)), None),
            ],
            renames: vec![RenameEntry {
                from: RepoPath::new("old").unwrap(),
                to: RepoPath::new("new").unwrap(),
                similarity: 100,
                exact: true,
            }],
            ..Default::default()
        };
        let files = pending(&resp);
        let shape: Vec<(&str, Option<&str>, bool)> = files
            .iter()
            .map(|f| (f.path, f.from.map(|(p, _)| p), f.prints_content()))
            .collect();
        assert_eq!(
            shape,
            [
                ("link", None, true),
                ("mode", None, false),
                ("new", Some("old"), false)
            ]
        );
        let mut fetched = 0;
        for f in &files {
            f.item(|_| -> Result<Vec<u8>> {
                fetched += 1;
                Ok(b"same\n".to_vec())
            })
            .unwrap();
        }
        assert_eq!(fetched, 2, "only the file and link, one side each");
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
        assert!(blocks[0].starts_with(
            "diff --git a/docs/a.md b/docs/b.md\nsimilarity index 80%\nrename from docs/a.md\n"
        ));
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
