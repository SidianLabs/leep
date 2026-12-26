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
}

#[derive(Args, Debug)]
pub struct DeleteArgs {
    /// The copy's number, or an older copy's folder name.
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub which: Option<String>,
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
    let dir = saved::dir(&ctx.wc.root);
    // Listing ages entries out, as keeping does: run under the lock.
    saved::clear_tmp(&dir);
    let pruned = saved::prune(&dir, None);
    let l = saved::list(&ctx.wc.root);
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
                    "bytes": m.files.iter().map(|f| f.size).sum::<u64>(),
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
    if l.entries.is_empty() && l.older.is_empty() {
        outln!("no saved copies");
        return Ok(0);
    }
    for (n, m) in &l.entries {
        match m {
            Ok(m) => {
                let bytes: u64 = m.files.iter().map(|f| f.size).sum();
                outln!(
                    "{n:>4}  {:<12} {:<20} {}, {}",
                    ago(m.time),
                    one_line(&m.command),
                    files_word(m.files.len()),
                    crate::cache_gc::human_bytes(bytes)
                );
            }
            Err(e) => outln!("{n:>4}  cannot be read: {}", e.message()),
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
    let dir = saved::dir(&ctx.wc.root);
    if saved::older_exists(&ctx.wc.root, which) {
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
    let n = number(&ctx.wc.root, which)?;
    let m = saved::read_manifest(&dir, n)?;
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
        outln!(
            "  not kept: {} ({}, {})",
            one_line(&k.path),
            crate::cache_gc::human_bytes(k.size),
            k.why
        );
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

/// The number of an entry there is; an older copy is named as such.
fn number(root: &std::path::Path, which: &str) -> Result<u64> {
    if saved::older_exists(root, which) {
        return Err(CliError::user(format!(
            "{which} is an older copy with no manifest: leep did not record its kinds or \
             modes, so it does not write it back"
        ))
        .with_hint(format!(
            "copy the files you want from .leep/saved/{which} by hand; `leep saved show {which}` \
             lists them"
        )));
    }
    saved::entry_number(which)
        .filter(|n| saved::dir(root).join(n.to_string()).is_dir())
        .ok_or_else(|| {
            CliError::not_found(format!("no saved copy {}", one_line(which)))
                .with_hint("`leep saved` lists them")
        })
}

/// What is at a kept file's path now.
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

fn restore(ctx: &mut Ctx, a: &RestoreArgs) -> Result<i32> {
    let root = ctx.wc.root.clone();
    let dir = saved::dir(&root);
    let n = number(&root, &a.which)?;
    let m = saved::read_manifest(&dir, n)?;
    if let Some(f) = &m.folder {
        return Err(CliError::user(format!(
            "saved copy {n} holds files of the folder {}, not of this working copy",
            one_line(f)
        ))
        .with_hint(format!("`leep saved show {n}` lists them")));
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
    // Look at every path before writing any: a refusal changes nothing.
    let mut plan = Vec::new();
    for (i, e) in &picked {
        let data = saved::read_file(&dir, n, *i, e)?;
        let abs = ctx.wc.abs_for_write(&e.path)?;
        let now = match fs::symlink_metadata(&abs) {
            Err(err) if status::is_absent(&err) => Now::Missing,
            Err(err) => return Err(super::restore::looking_at(&e.path, err)),
            Ok(md) if md.is_dir() => Now::Folder,
            Ok(md) => {
                let f = status::scan_file(&abs, &md, None)?;
                if f.content == e.hash && crate::materialize::same_kind(f.kind, e.kind.file_kind())
                {
                    Now::Same
                } else if ctx.wc.state.files.contains_key(&e.path)
                    && !dirty.contains_key(e.path.as_str())
                {
                    Now::Clean
                } else {
                    Now::Other
                }
            }
        };
        plan.push((e, data, now));
    }
    if let Some((e, _, _)) = plan.iter().find(|(_, _, now)| matches!(now, Now::Folder)) {
        return Err(CliError::user(format!(
            "{} is a folder now; nothing was restored",
            one_line(&e.path)
        )));
    }
    let others: Vec<&str> = plan
        .iter()
        .filter(|(_, _, now)| matches!(now, Now::Other))
        .map(|(e, _, _)| e.path.as_str())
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
    let kept = match others.is_empty() {
        true => saved::Kept::default(),
        false => saved::keep(
            &root,
            &Keeping {
                command: "saved restore",
                base: ctx.wc.state.base,
                target: None,
                paths: others.iter().map(|p| (*p, Did::Overwrote)).collect(),
            },
            saved::MAX_FILE,
        )?,
    };
    if !ctx.json {
        for line in kept.not_kept_lines() {
            eprintln!("{line}");
        }
    }
    let tmp = crate::materialize::tmp_dir(&root);
    let (mut restored, mut unchanged) = (Vec::new(), Vec::new());
    for (e, data, now) in &plan {
        if matches!(now, Now::Same) {
            unchanged.push(e.path.clone());
            continue;
        }
        if !kept.still(&root, &e.path) {
            return Err(CliError::user(format!(
                "{} changed while its copy was kept; it was not written over",
                one_line(&e.path)
            ))
            .map_message(|m| part_way(m, &restored)));
        }
        let abs = ctx.wc.abs_for_write(&e.path)?;
        crate::materialize::write_file(&tmp, &abs, data, e.kind.file_kind())
            .map_err(|err| err.map_message(|m| part_way(m, &restored)))?;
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

/// The kept permission bits, where the file system has them.
fn set_mode(abs: &std::path::Path, e: &saved::Entry) {
    #[cfg(unix)]
    if let (Some(mode), false) = (e.mode, e.kind == Kind::Symlink) {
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
            let l = saved::list(root);
            l.entries
                .iter()
                .map(|(n, _)| n.to_string())
                .chain(l.older.iter().map(|(name, _, _)| name.clone()))
                .collect()
        }
        (Some(w), false) => vec![w.clone()],
        (None, false) => unreachable!("clap requires one"),
    };
    let mut done = Vec::new();
    for name in &names {
        saved::delete(root, name)?;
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
