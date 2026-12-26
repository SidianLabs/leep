//! `leep saved`: list, show, bring back and delete the copies commands
//! keep of the uncommitted work they discard (ADR 0146).

use std::collections::HashMap;
use std::fs;

use clap::{Args, Subcommand};
use leep_core::outln;
use serde_json::json;

use super::Ctx;
use crate::error::{CliError, Result};
use crate::fmt::one_line;
use crate::saved::{self, Did, Keeping, Kind};
use crate::status;

#[derive(Args, Debug)]
pub struct SavedArgs {
    #[command(subcommand)]
    pub cmd: Option<SavedCmd>,
}

#[derive(Subcommand, Debug)]
pub enum SavedCmd {
    /// List the saved copies, newest first (the default).
    List,
    /// List the files of one saved copy.
    Show(Which),
    /// Write the files of a saved copy back where they were.
    Restore(RestoreArgs),
    /// Delete saved copies.
    Delete(DeleteArgs),
}

#[derive(Args, Debug)]
pub struct Which {
    /// The copy's number from `leep saved`, or an older copy's folder name.
    pub which: String,
}

#[derive(Args, Debug)]
pub struct RestoreArgs {
    /// The copy's number from `leep saved`.
    pub which: String,
    /// Only these paths (files or folders); all by default.
    pub paths: Vec<String>,
    /// Also write over a path holding other uncommitted work, keeping a
    /// copy of that work first.
    #[arg(long)]
    pub force: bool,
    /// With `--force`: write over work too large to keep a copy of (over
    /// 64 MiB) without one.
    #[arg(long, requires = "force")]
    pub discard_unkept: bool,
    /// Write the files into DIR instead, a new or empty folder whose parent
    /// exists, outside `.leep`: for the copy of a removed workspace, or to
    /// look at a copy beside your work. Nothing is written over; inside the
    /// working copy, the files are new files there.
    #[arg(long, value_name = "DIR", conflicts_with = "force")]
    pub to: Option<std::path::PathBuf>,
}

#[derive(Args, Debug)]
pub struct DeleteArgs {
    /// The copies' numbers, or older copies' folder names. Each is
    /// looked up before any is deleted.
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub which: Vec<String>,
    /// Every saved copy, older ones too.
    #[arg(long)]
    pub all: bool,
}

pub fn run(ctx: &mut Ctx, args: &SavedArgs) -> Result<i32> {
    match &args.cmd {
        None | Some(SavedCmd::List) => list(ctx),
        Some(SavedCmd::Show(w)) => show(ctx, &w.which),
        Some(SavedCmd::Restore(a)) => restore(ctx, a),
        Some(SavedCmd::Delete(a)) => delete(ctx, a),
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn ago(t: u64) -> String {
    super::session::ago(now(), i64::try_from(t).unwrap_or(i64::MAX))
}

fn files_word(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

fn list(ctx: &Ctx) -> Result<i32> {
    // Listing ages entries out, as keeping does: run under the lock.
    let pruned = match saved::open_dir(&ctx.wc.root)? {
        Some(dir) => {
            saved::clear_tmp(&dir);
            saved::prune(&dir, &[])
        }
        None => Vec::new(),
    };
    let l = saved::list(&ctx.wc.root)?;
    if ctx.json {
        let entries: Vec<_> = l
            .entries
            .iter()
            .map(|(n, m)| match m {
                Ok(m) => json!({
                    "entry": n,
                    "time": m.time,
                    "command": m.command,
                    "files": m.files.len(),
                    "bytes": m.files.iter().fold(0u64, |t, f| t.saturating_add(f.size)),
                    "not_kept": m.not_kept.len(),
                }),
                Err(e) => json!({ "entry": n, "error": e.message() }),
            })
            .collect();
        let older: Vec<_> = l
            .older
            .iter()
            .map(|(name, time, files)| json!({ "name": name, "time": time, "files": files }))
            .collect();
        super::print_json(&json!({ "entries": entries, "older": older, "pruned": pruned }))?;
        return Ok(0);
    }
    if let Some(line) = saved::aged_out_line(&pruned) {
        outln!("{line}");
    }
    if l.entries.is_empty() && l.older.is_empty() {
        outln!("no saved copies");
        return Ok(0);
    }
    for (n, m) in &l.entries {
        match m {
            Ok(m) => {
                let bytes = m.files.iter().fold(0u64, |t, f| t.saturating_add(f.size));
                outln!(
                    "{n:>4}  {:<12} {:<20} {}, {}",
                    ago(m.time),
                    one_line(&m.command),
                    files_word(m.files.len()),
                    crate::cache_gc::human_bytes(bytes)
                );
            }
            Err(e) => outln!(
                "{n:>4}  cannot be read, never aged out (`leep saved delete {n}`): {}",
                one_line(e.message())
            ),
        }
    }
    if !l.older.is_empty() {
        outln!("older copies, no manifest (`leep saved show NAME`):");
        for (name, time, files) in &l.older {
            outln!("  {name}  {}  {}", ago(*time), files_word(*files));
        }
    }
    Ok(0)
}

fn show(ctx: &Ctx, which: &str) -> Result<i32> {
    if saved::older_exists(&ctx.wc.root, which)? {
        let dir = saved::dir(&ctx.wc.root);
        let files = saved::older_files(&dir.join(which));
        if ctx.json {
            super::print_json(&json!({ "name": which, "files": files }))?;
        } else {
            outln!("older copy {which}, no manifest: files named by path, kinds not recorded");
            for f in &files {
                outln!("  {}", one_line(f));
            }
        }
        return Ok(0);
    }
    let (dir, n) = number(&ctx.wc.root, which)?;
    let m = saved::check_entry(&dir, n)?;
    if ctx.json {
        super::print_json(&json!({ "entry": n, "manifest": m }))?;
        return Ok(0);
    }
    outln!(
        "{n}: {} {}, {}",
        one_line(&m.command),
        ago(m.time),
        files_word(m.files.len())
    );
    if let Some(f) = &m.folder {
        outln!("from the folder {}", one_line(f));
    }
    for e in &m.files {
        let did = match e.did {
            Did::Overwrote => "overwritten",
            Did::Deleted => "deleted",
        };
        outln!(
            "  {}  ({}, {}, {did})",
            one_line(&e.path),
            kind_word(e.kind),
            crate::cache_gc::human_bytes(e.size)
        );
    }
    for k in &m.not_kept {
        outln!("  {}", saved::not_kept_line(k));
    }
    Ok(0)
}

fn kind_word(k: Kind) -> &'static str {
    match k {
        Kind::Regular => "file",
        Kind::Executable => "executable",
        Kind::Symlink => "link",
    }
}

/// The folder and number of an entry there is; an older copy is named as
/// such.
fn number(root: &std::path::Path, which: &str) -> Result<(std::path::PathBuf, u64)> {
    if saved::older_exists(root, which)? {
        return Err(CliError::user(format!(
            "{which} is an older copy with no manifest: leep did not record its kinds or \
             modes, so it does not write it back"
        ))
        .with_hint(format!(
            "copy the files you want from .leep/saved/{which} by hand; `leep saved show {which}` \
             lists them"
        )));
    }
    let missing = || {
        CliError::not_found(format!("no saved copy {}", one_line(which)))
            .with_hint("`leep saved` lists them")
    };
    let dir = saved::open_dir(root)?.ok_or_else(missing)?;
    let n = saved::entry_number(which)
        .filter(|n| fs::symlink_metadata(dir.join(n.to_string())).is_ok_and(|m| m.is_dir()))
        .ok_or_else(missing)?;
    Ok((dir, n))
}

/// What is at a kept file's path now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Now {
    Missing,
    /// Holds what was kept.
    Same,
    /// The committed file, unchanged since the base.
    Clean,
    /// Uncommitted work of its own: an edit, a new or an ignored file.
    Other,
    Folder,
}

/// How `e`'s path looks now.
fn now_at(ctx: &Ctx, e: &saved::Entry, dirty: &HashMap<&str, status::Change>) -> Result<Now> {
    let abs = ctx.wc.abs_for_write(&e.path)?;
    Ok(match fs::symlink_metadata(&abs) {
        Err(err) if status::is_absent(&err) => Now::Missing,
        Err(err) => return Err(super::restore::looking_at(&e.path, err)),
        Ok(md) if md.is_dir() => Now::Folder,
        Ok(md) => {
            let f = status::scan_file(&abs, &md, None)?;
            // Where the disk ignores case, the file found may be a tracked
            // one spelled otherwise: it is that file.
            let tracked = tracked_as(ctx, &e.path);
            if f.content == e.hash && crate::materialize::same_kind(f.kind, e.kind.file_kind()) {
                Now::Same
            } else if tracked.is_some_and(|(q, b)| b.content == f.content && !dirty.contains_key(q))
            {
                Now::Clean
            } else {
                Now::Other
            }
        }
    })
}

/// The tracked file at `path`: by that name, or, where the disk ignores
/// case, by another spelling of it.
fn tracked_as<'a>(ctx: &'a Ctx, path: &'a str) -> Option<(&'a str, &'a crate::state::FileState)> {
    if let Some(b) = ctx.wc.state.files.get(path) {
        return Some((path, b));
    }
    if !status::folds_case(&ctx.wc.root) {
        return None;
    }
    let low = path.to_lowercase();
    ctx.wc
        .state
        .files
        .iter()
        .find(|(q, _)| q.to_lowercase() == low)
        .map(|(q, b)| (q.as_str(), b))
}

fn restore(ctx: &mut Ctx, a: &RestoreArgs) -> Result<i32> {
    let root = ctx.wc.root.clone();
    let (dir, n) = number(&root, &a.which)?;
    let m = saved::check_entry(&dir, n)?;
    if let Some(to) = &a.to {
        return restore_to(ctx, a, to, &dir, n, &m);
    }
    if let Some(f) = &m.folder {
        return Err(CliError::user(format!(
            "saved copy {n} holds files of the folder {}, not of this working copy",
            one_line(f)
        ))
        .with_hint(format!(
            "`leep saved restore {n} --to DIR` writes them into DIR, a new or empty folder"
        )));
    }
    let specs: Vec<String> = a
        .paths
        .iter()
        .map(|p| super::restore::repo_spec(ctx, p))
        .collect::<Result<_>>()?;
    let picked: Vec<(usize, &saved::Entry)> = m
        .files
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            specs.is_empty() || specs.iter().any(|s| super::restore::within(&e.path, s))
        })
        .collect();
    if picked.is_empty() {
        return Err(CliError::not_found(format!(
            "saved copy {n} holds none of {}",
            specs
                .iter()
                .map(|s| one_line(s))
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .with_hint(format!("`leep saved show {n}` lists its files")));
    }
    crate::materialize::clear_tmp(&root);
    let st = status::status(&ctx.wc)?;
    let dirty: HashMap<&str, status::Change> = st
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e.change))
        .collect();
    // Look at every path, and check every copy, before writing any: a
    // refusal changes nothing. No copy is held meanwhile.
    let mut plan = Vec::new();
    for (i, e) in &picked {
        saved::verify_file(&dir, n, *i, e)?;
        plan.push((*i, *e, now_at(ctx, e, &dirty)?));
    }
    if let Some((_, e, _)) = plan.iter().find(|(_, _, now)| *now == Now::Folder) {
        return Err(CliError::user(format!(
            "{} is a folder now; nothing was restored",
            one_line(&e.path)
        )));
    }
    let others: Vec<&str> = plan
        .iter()
        .filter(|(_, _, now)| *now == Now::Other)
        .map(|(_, e, _)| e.path.as_str())
        .collect();
    if !others.is_empty() && !a.force {
        return Err(CliError::user(format!(
            "{} hold{} other uncommitted work; nothing was restored",
            others
                .iter()
                .map(|p| one_line(p))
                .collect::<Vec<_>>()
                .join(", "),
            if others.len() == 1 { "s" } else { "" }
        ))
        .with_hint(format!(
            "`leep saved restore {n} --force` keeps a copy of that work first, then writes over it"
        )));
    }
    // With --force, the work written over is kept first, like any
    // discard: a file too large to keep stops it without --discard-unkept.
    let kept = saved::keep_first(
        &root,
        &Keeping {
            command: "saved restore",
            base: ctx.wc.state.base,
            target: None,
            paths: others.iter().map(|p| (*p, Did::Overwrote)).collect(),
            in_use: vec![n],
        },
        saved::Unkept::Refuse("--discard-unkept"),
        a.discard_unkept,
    )?;
    let tmp = crate::materialize::tmp_dir(&root);
    let (mut restored, mut unchanged) = (Vec::new(), Vec::new());
    for (i, e, planned) in &plan {
        if *planned == Now::Same {
            unchanged.push(e.path.clone());
            continue;
        }
        let stop = |m: String, restored: &[String]| part_way(m, restored);
        crate::materialize::test_hook::before_write(&e.path);
        // Looked at again just before its write: a path that is no longer
        // as planned (or as kept) is not written over.
        let again =
            now_at(ctx, e, &dirty).map_err(|err| err.map_message(|m| stop(m, &restored)))?;
        let as_planned = match planned {
            Now::Other => kept.look(&root, &e.path) != saved::Look::Changed,
            p => again == *p,
        };
        if !as_planned {
            return Err(CliError::user(format!(
                "{} changed since it was looked at; it was not written over",
                one_line(&e.path)
            ))
            .with_hint(format!("`leep saved restore {n}` looks at it anew"))
            .map_message(|m| stop(m, &restored)));
        }
        let abs = ctx
            .wc
            .abs_for_write(&e.path)
            .map_err(|err| err.map_message(|m| stop(m, &restored)))?;
        let data = saved::read_file(&dir, n, *i, e)
            .map_err(|err| err.map_message(|m| stop(m, &restored)))?;
        crate::materialize::write_file(&tmp, &abs, &data, e.kind.file_kind())
            .map_err(|err| err.map_message(|m| stop(m, &restored)))?;
        set_mode(&abs, e);
        restored.push(e.path.clone());
    }
    if ctx.json {
        let mut v = json!({ "entry": n, "restored": restored, "unchanged": unchanged });
        if kept.entry.is_some() || !kept.not_kept.is_empty() {
            v["saved"] = kept.json();
        }
        super::print_json(&v)?;
        return Ok(0);
    }
    for p in &restored {
        outln!("restored {}", one_line(p));
    }
    for p in &unchanged {
        outln!("{} already holds the saved copy", one_line(p));
    }
    if let Some(line) = kept.line() {
        outln!("{line}");
    }
    Ok(0)
}

/// `m`, naming what was written back before it.
fn part_way(m: String, restored: &[String]) -> String {
    match restored.is_empty() {
        true => m,
        false => format!(
            "{m}; restored before that: {}",
            restored
                .iter()
                .map(|p| one_line(p))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `saved restore N --to DIR`: the entry's files (or those at or below
/// `a.paths`, taken as the entry names them) written into `to`, a new or
/// empty folder outside `.leep`. Every copy is checked before the first
/// write, and nothing is written over: each file is created new, and the
/// links after the files, so none is written through one.
fn restore_to(
    ctx: &Ctx,
    a: &RestoreArgs,
    to: &std::path::Path,
    dir: &std::path::Path,
    n: u64,
    m: &saved::Manifest,
) -> Result<i32> {
    let specs: Vec<String> = a
        .paths
        .iter()
        .map(|p| {
            let p = p.replace('\\', "/");
            let p = p.trim_start_matches("./").trim_end_matches('/');
            if p == "." {
                String::new()
            } else {
                p.to_string()
            }
        })
        .collect();
    let picked: Vec<(usize, &saved::Entry)> = m
        .files
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            specs.is_empty() || specs.iter().any(|s| super::restore::within(&e.path, s))
        })
        .collect();
    if picked.is_empty() {
        return Err(CliError::not_found(format!(
            "saved copy {n} holds none of {}",
            specs
                .iter()
                .map(|s| one_line(s))
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .with_hint(format!("`leep saved show {n}` lists its files")));
    }
    let abs = std::env::current_dir()?.join(to);
    let shown = abs.display().to_string();
    let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) else {
        return Err(CliError::user(format!("{shown} cannot hold the copy")));
    };
    let parent = crate::paths::canonical(parent).map_err(|_| {
        CliError::user(format!(
            "the folder {} does not exist; nothing was written",
            parent.display()
        ))
        .with_hint("make it first, or name a folder in one that exists")
    })?;
    let leep_dir = crate::paths::canonical(&ctx.wc.root.join(crate::state::DIR))
        .unwrap_or_else(|_| ctx.wc.root.join(crate::state::DIR));
    let abs = parent.join(name);
    if abs.starts_with(&leep_dir) {
        return Err(CliError::user(format!(
            "{shown} is inside .leep, which leep keeps to itself; nothing was written"
        ))
        .with_hint("name a folder outside .leep"));
    }
    match fs::symlink_metadata(&abs) {
        Ok(md) if md.file_type().is_symlink() => {
            return Err(CliError::user(format!(
                "{shown} is a symbolic link; nothing was written"
            )))
        }
        Ok(md) if md.is_dir() => {
            if fs::read_dir(&abs)?.next().is_some() {
                return Err(
                    CliError::user(format!("{shown} is not empty; nothing was written"))
                        .with_hint("name a new folder, or an empty one"),
                );
            }
        }
        Ok(_) => {
            return Err(CliError::user(format!(
                "{shown} is a file; nothing was written"
            )))
        }
        Err(e) if status::is_absent(&e) => {}
        Err(e) => return Err(e.into()),
    }
    for (i, e) in &picked {
        saved::verify_file(dir, n, *i, e)?;
    }
    if !abs.exists() {
        fs::create_dir(&abs)?;
    }
    let mut wrote: Vec<String> = Vec::new();
    // Files first, then links: a link of the entry never stands where a
    // file of it is written (the manifest has no path below another).
    let mut order: Vec<&(usize, &saved::Entry)> = picked.iter().collect();
    order.sort_by_key(|(_, e)| e.kind == Kind::Symlink);
    for (i, e) in order {
        let dest = abs.join(&e.path);
        let mut made = false;
        let written = (|| -> Result<()> {
            let data = saved::read_file(dir, n, *i, e)?;
            if let Some(p) = dest.parent() {
                fs::create_dir_all(p)?;
            }
            if e.kind == Kind::Symlink {
                write_link(&dest, &data)?;
            } else {
                use std::io::Write;
                let mut f = fs::File::options()
                    .write(true)
                    .create_new(true)
                    .open(&dest)?;
                made = true;
                f.write_all(&data)?;
                f.sync_all()?;
                set_mode(&dest, e);
            }
            Ok(())
        })();
        if let Err(err) = written {
            // Never leave a file half written: it was made here, by this.
            if made {
                let _ = fs::remove_file(&dest);
            }
            return Err(err.map_message(|msg| {
                format!(
                    "{msg}; {} of {} files of saved copy {n} were written to {shown}",
                    wrote.len(),
                    picked.len()
                )
            }));
        }
        wrote.push(e.path.clone());
    }
    if ctx.json {
        super::print_json(&json!({ "entry": n, "to": abs, "restored": wrote }))?;
    } else {
        outln!(
            "wrote {} of saved copy {n} to {shown}",
            files_word(wrote.len())
        );
    }
    Ok(0)
}

/// A link holding `target`'s bytes; where links are not made, a file.
fn write_link(dest: &std::path::Path, target: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), dest)
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        fs::File::options()
            .write(true)
            .create_new(true)
            .open(dest)?
            .write_all(target)
    }
}

/// The kept permission bits, where the file system has them.
fn set_mode(abs: &std::path::Path, e: &saved::Entry) {
    #[cfg(unix)]
    if let (Some(mode), false) = (e.write_mode(), e.kind == Kind::Symlink) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(abs, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (abs, e);
}

fn delete(ctx: &Ctx, a: &DeleteArgs) -> Result<i32> {
    let root = &ctx.wc.root;
    let names: Vec<String> = match (&a.which, a.all) {
        (_, true) => {
            let l = saved::list(root)?;
            l.entries
                .iter()
                .map(|(n, _)| n.to_string())
                .chain(l.older.iter().map(|(name, _, _)| name.clone()))
                .collect()
        }
        (w, false) => {
            let mut seen = std::collections::HashSet::new();
            w.iter().filter(|n| seen.insert(*n)).cloned().collect()
        }
    };
    // Every name is found before the first is deleted: a typo deletes
    // nothing.
    let found = names
        .iter()
        .map(|n| saved::deletable(root, n).map(|at| (n, at)))
        .collect::<Result<Vec<_>>>()?;
    let mut done: Vec<String> = Vec::new();
    for (name, at) in found {
        if let Err(e) = std::fs::remove_dir_all(&at) {
            let gone = match done.len() {
                0 => "none was deleted".to_string(),
                _ => format!(
                    "deleted before it: {}",
                    done.iter()
                        .map(|d| one_line(d))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            return Err(CliError::from(e).map_message(|m| {
                format!(
                    "saved copy {} could not be deleted ({m}); {gone}",
                    one_line(name)
                )
            }));
        }
        done.push(name.clone());
    }
    if ctx.json {
        super::print_json(&json!({ "deleted": done }))?;
    } else if done.is_empty() {
        outln!("no saved copies");
    } else {
        for d in &done {
            outln!("deleted saved copy {}", one_line(d));
        }
    }
    Ok(0)
}
