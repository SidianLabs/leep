//! `leep review show`: one view of a change under review, so a reviewer
//! does not piece it together from `review inbox`, `show`, `review status`
//! and `diff`. `--checkout DIR` also writes the change's tree into a
//! fresh directory, so a reviewer can build and test it without touching
//! their own working copy or its ref.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use clap::Args;
use leep_core::api::{ChangesetInfo, PathReview, ReviewRequestEntry, ReviewStatusResponse};
use leep_core::ChangesetId;
use serde::Serialize;

use super::diff::{diff_items, patch_text, Item, PathFilter};
use super::review::{path_state, status_parts};
use super::review_range::Range;
use super::review_request::entry_lines;
use super::{print_json, Ctx, Remote};
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{plural, short, utc_time, FileStat};
use crate::state::{Config, WorkCopy};

#[derive(Args, Debug)]
pub struct ShowArgs {
    /// A review request (`#N`, or `N` when such a request exists) or a
    /// changeset: id, ref name, or `@` for the working copy base.
    pub id: String,
    /// Ref to judge against (default: the request's ref, else the target
    /// ref).
    #[arg(long = "ref")]
    pub target_ref: Option<String>,
    /// Also print the whole diff.
    #[arg(long)]
    pub diff: bool,
    /// Also check the changeset out into DIR, a new or empty directory
    /// outside any working copy, to build and test it there. Your own
    /// working copy and its ref are left alone.
    #[arg(long, value_name = "DIR")]
    pub checkout: Option<PathBuf>,
    /// Only this file or directory (a repository path); repeat for more.
    /// Limits the paths, the stat and `--diff`.
    #[arg(long = "path", value_name = "PATH")]
    pub path: Vec<String>,
    /// Only these paths: `leep review show N --diff -- PATH...`.
    #[arg(last = true, value_name = "PATH")]
    pub paths: Vec<String>,
}

/// Where `--checkout` put the change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Scratch {
    pub dir: PathBuf,
    pub base: ChangesetId,
    pub target_ref: String,
    pub written: usize,
    /// Test commands guessed from the files at the root.
    pub test: Vec<String>,
}

/// `--json`: the parts, each as its own command prints it.
#[derive(Serialize)]
struct Out<'a> {
    changeset: &'a ChangesetInfo,
    requests: &'a [ReviewRequestEntry],
    status: &'a ReviewStatusResponse,
    stat: &'a [FileStat],
    #[serde(skip_serializing_if = "Option::is_none")]
    diff: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkout: Option<&'a Scratch>,
    /// Every changeset a land would add, when that is more than this one;
    /// `stat` and `diff` then cover them all.
    #[serde(skip_serializing_if = "Option::is_none")]
    range: Option<&'a Range>,
}

/// A request number: `#N`, or digits short enough not to be meant as a
/// changeset prefix first.
pub(crate) fn request_number(id: &str) -> Option<(u64, bool)> {
    if let Some(n) = id.strip_prefix('#') {
        return n.parse().ok().map(|n| (n, true));
    }
    (id.len() <= 6 && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        .then(|| id.parse().ok().map(|n| (n, false)))
        .flatten()
}

/// What a reviewer names: a review request (`#N`, or `N` when such a
/// request exists) or a changeset. Answers the changeset and the request
/// when one was named. Bare digits that are both a request number and a
/// different changeset's prefix are refused rather than guessed, since a
/// verdict on the wrong changeset is easy to miss.
pub(crate) fn resolve_request_or_rev(
    r: &Remote,
    id: &str,
) -> Result<(ChangesetId, Option<ReviewRequestEntry>)> {
    let asked = match request_number(id) {
        Some((n, sure)) => match r.client.review_request(n) {
            Ok(e) => Some((e, sure)),
            Err(e) if !sure && e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        },
        None => None,
    };
    match asked {
        Some((e, sure)) => {
            let cs = e.request.changeset;
            // Four hex digits is the shortest prefix a changeset resolves by.
            if !sure && id.len() >= 4 {
                if let Ok(other) = r.resolve(id) {
                    if other != cs {
                        return Err(CliError::user(format!(
                            "{id} is both review request #{id} (changeset {}) and changeset {}; \
                             say #{id} for the request or give a longer changeset id",
                            short(cs),
                            short(other)
                        )));
                    }
                }
            }
            Ok((cs, Some(e)))
        }
        None => r.resolve(id).map(|cs| (cs, None)).map_err(|e| {
            // Bare digits that are neither: say the request first, since
            // that is what a number in the inbox's list looks like.
            match request_number(id) {
                Some((n, false)) if e.kind() == ErrorKind::NotFound => CliError::not_found(
                    format!("there is no review request #{n}, and no changeset or revision {id}"),
                )
                .with_hint("`leep review inbox` lists the requests waiting for you"),
                _ => e,
            }
        }),
    }
}

pub fn show(r: &Remote, args: &ShowArgs) -> Result<i32> {
    let (id, asked) = resolve_request_or_rev(r, &args.id)?;
    // Every request for the changeset, the asked one first. An older
    // server without requests has none.
    let mut requests: Vec<ReviewRequestEntry> = asked.into_iter().collect();
    if let Ok(all) = r.client.review_requests(&[("changeset", id.to_string())]) {
        for e in all.requests {
            if !requests.iter().any(|q| q.request.id == e.request.id) {
                requests.push(e);
            }
        }
    }
    let target = args
        .target_ref
        .clone()
        .or_else(|| requests.first().map(|e| e.request.target_ref.clone()))
        .unwrap_or_else(|| r.target_ref.to_string());
    let raw: Vec<String> = args.path.iter().chain(&args.paths).cloned().collect();
    let filter = PathFilter::from_repo_paths(&raw)?;
    let info = r.client.get_changeset(&id)?;
    let mut st = r.client.review_status(&id, &target)?;
    // A rejection's reasons are about the whole change, not the paths shown.
    let reasons = super::review::reasons_if_rejected(r, &st);
    let all_paths = st.paths.len();
    st.paths.retain(|p| filter.matches(p.path.as_str()));
    // A request is about everything its land adds (stack entries, merges),
    // so the stat and diff start where the change leaves the ref, not at
    // the tip's parent. Best effort: without the range, the tip alone.
    let range = super::review_range::landing_range(r, id, &target)
        .ok()
        .filter(|g| g.is_stack() && g.base.is_some());
    let range_status = range
        .as_ref()
        .map(|g| super::review_range::statuses(r, g))
        .unwrap_or_default();
    let parent = match &range {
        Some(g) => g.base,
        None => info.changeset.parents.first().copied(),
    };
    let resp = filter.apply(r.client.diff(parent.as_ref(), &id, None)?);
    let items = diff_items(r, &resp)?;
    let stat: Vec<FileStat> = items.iter().map(Item::stat).collect();
    let diff = match args.diff {
        true => Some(patch_text(&items, false)?),
        false => None,
    };
    let scratch = match &args.checkout {
        Some(dir) => Some(checkout_into(r, id, &target, dir)?),
        None => None,
    };
    if r.json {
        print_json(&Out {
            changeset: &info,
            requests: &requests,
            status: &st,
            stat: &stat,
            diff,
            checkout: scratch.as_ref(),
            range: range.as_ref(),
        })?;
        return Ok(0);
    }
    let mut lines = Vec::new();
    if let Some(g) = &range {
        lines.extend(land_lead(g, &range_status));
    }
    lines.extend(show_lines(&info, &requests, &st, &reasons, &stat));
    if let Some(g) = &range {
        mark_alone(&mut lines, &st, g);
        lines.extend(range_lines(g, &range_status));
    }
    if !filter.is_empty() {
        lines.push(format!(
            "(showing {} of {} changed paths: {})",
            st.paths.len(),
            all_paths,
            filter.0.join(" ")
        ));
    }
    // Everything above the diff comes from the server; the diff is the
    // files' own lines.
    let mut out = crate::fmt::block(&lines.join("\n"));
    out.push('\n');
    if let Some(s) = &scratch {
        out.push('\n');
        out.push_str(&scratch_lines(s).join("\n"));
        out.push('\n');
    }
    if let Some(d) = diff {
        out.push('\n');
        out.push_str(&crate::term::diff(&d));
    }
    crate::term::page(&out, false)?;
    Ok(0)
}

/// Make `dir` a working copy of its own at `id`, with the same checkout
/// code and blob cache `leep init` uses. Its target ref is the one the
/// change is judged against, so `leep status` and `leep diff` there read
/// as they would for the author. The reviewer's working copy is never
/// opened for writing, and no ref moves.
fn checkout_into(r: &Remote, id: ChangesetId, target: &str, dir: &Path) -> Result<Scratch> {
    let made = match fs::read_dir(dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(CliError::user(format!(
                    "{} is not empty; --checkout wants a new or empty directory",
                    dir.display()
                )));
            }
            false
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            true
        }
        Err(e) => return Err(e.into()),
    };
    let root = crate::paths::canonical(dir)?;
    // Inside another working copy the files would show up there as
    // untracked, which is the touching this option exists to avoid.
    if let Some(outer) = root
        .parent()
        .and_then(|p| WorkCopy::discover(p).ok())
        .map(|w| w.root)
    {
        if made {
            let _ = fs::remove_dir_all(&root);
        }
        return Err(CliError::user(format!(
            "{} is inside the working copy {}; pick a directory outside it (such as one under {})",
            dir.display(),
            outer.display(),
            std::env::temp_dir().display()
        )));
    }
    let wc = WorkCopy::init(
        &root,
        Config {
            server: r.client.server().to_string(),
            target_ref: target.to_string(),
            prefixes: Vec::new(),
            token: None,
            author: None,
            commit: Default::default(),
            land: Default::default(),
            profile: None,
            extra: Vec::new(),
        },
    )?;
    r.cache.register(&root);
    let mut ctx = Ctx {
        wc,
        client: r.client.clone(),
        cache: r.cache.clone(),
        json: r.json,
    };
    let stats = match crate::materialize::materialize(&mut ctx, id, false) {
        Ok(s) => s,
        Err(e) => {
            if made {
                let _ = fs::remove_dir_all(&root);
            } else {
                super::init::undo_checkout(&ctx, &root, &HashSet::new());
            }
            return Err(e);
        }
    };
    let names: Vec<&str> = ctx
        .wc
        .state
        .files
        .keys()
        .filter(|p| !p.contains('/'))
        .map(String::as_str)
        .collect();
    Ok(Scratch {
        dir: root,
        base: id,
        target_ref: target.to_string(),
        written: stats.written,
        test: test_commands(&names),
    })
}

/// The usual test command of each build file at the repository's root,
/// so the hint is one a reviewer can paste.
pub fn test_commands(root_files: &[&str]) -> Vec<String> {
    let has = |n: &str| root_files.contains(&n);
    let mut out = Vec::new();
    if has("Cargo.toml") {
        out.push("cargo test --workspace".to_string());
    }
    if has("package.json") {
        out.push("npm test".to_string());
    }
    if has("go.mod") {
        out.push("go test ./...".to_string());
    }
    if has("pyproject.toml") || has("setup.py") {
        out.push("python -m pytest".to_string());
    }
    if has("Makefile") {
        out.push("make test".to_string());
    }
    out
}

/// What `review show` adds when the land adds more than the changeset
/// shown: each changeset with its review state, and that the stat and diff
/// cover them all.
pub fn range_lines(g: &Range, status: &[(ChangesetId, ReviewStatusResponse)]) -> Vec<String> {
    let mut out = vec![
        String::new(),
        format!(
            "A land adds {} to {}; the stat and diff cover them all{}:",
            super::review_range::size_text(g),
            g.target_ref,
            g.base
                .map_or_else(String::new, |b| format!(" (from {})", short(b)))
        ),
    ];
    out.extend(super::review_range::entry_lines(g, status, 30));
    let waiting = status.iter().filter(|(_, st)| !st.approved).count();
    if waiting > 0 {
        out.push(format!(
            "{} of them {} not approved yet; `leep review approve` with the request or the \
             top changeset approves them all.",
            waiting,
            if waiting == 1 { "is" } else { "are" }
        ));
    }
    out
}

/// The first lines when a land adds more than the changeset shown: what
/// that land still needs. The changeset's own state comes later and may
/// read as done ("approved") while the rest waits. Nothing when the ref
/// needs no review, which the status says itself.
pub fn land_lead(g: &Range, status: &[(ChangesetId, ReviewStatusResponse)]) -> Vec<String> {
    if status
        .iter()
        .any(|(_, st)| super::review::no_review_required(st).is_some())
    {
        return Vec::new();
    }
    let waiting = status.iter().filter(|(_, st)| !st.approved).count();
    let line = lead_text(
        &g.target_ref,
        &super::review_range::size_text(g),
        g.len(),
        g.truncated,
        status.len(),
        waiting,
    );
    vec![line, String::new()]
}

/// [`land_lead`]'s line: a land of `len` changesets (`size` as said,
/// `truncated` when older ones were not read), of which `read` had a review
/// state and `waiting` of those are not approved.
fn lead_text(
    target: &str,
    size: &str,
    len: usize,
    truncated: bool,
    read: usize,
    waiting: usize,
) -> String {
    let need = |n: usize| if n == 1 { "needs" } else { "need" };
    let unread = len.saturating_sub(read);
    let to = format!("To land on {target}:");
    if read == 0 {
        return format!("{to} the review state of the {size} it adds could not be read.");
    }
    if truncated {
        let some = match waiting {
            0 => format!(
                "none of the {} read needs review",
                plural(read, "changeset")
            ),
            n => format!(
                "{n} of the {} read still {} review",
                plural(read, "changeset"),
                need(n)
            ),
        };
        return format!(
            "{to} {some}, and the land adds older ones that were not read (only {} are).",
            super::review_range::RANGE_CAP
        );
    }
    if unread > 0 {
        let of_those = match waiting {
            0 => "none of those needs review".to_string(),
            n => format!("{n} of those still {} review", need(n)),
        };
        return format!(
            "{to} of the {size} it adds, the review state of {read} could be read and {of_those}; \
             that of the other {unread} could not be read."
        );
    }
    match waiting {
        0 => format!("{to} all {size} it adds are approved."),
        n if n == len => format!("{to} all {size} it adds still need review (listed below)."),
        n => format!(
            "{to} {n} of the {size} it adds still {} review (listed below).",
            need(n)
        ),
    }
}

/// In a stack, the shown changeset's own state line says it is that
/// changeset's alone, so "approved" is not read as the land's.
fn mark_alone(lines: &mut [String], st: &ReviewStatusResponse, g: &Range) {
    let head = format!("changeset {} on {}: ", short(st.changeset), st.target_ref);
    if let Some(l) = lines.iter_mut().find(|l| l.starts_with(&head)) {
        l.push_str(&format!(
            " (this changeset alone; a land adds {})",
            super::review_range::size_text(g)
        ));
    }
}

/// What `--checkout` did and how to use it.
pub fn scratch_lines(s: &Scratch) -> Vec<String> {
    let dir = s.dir.display();
    let mut out = vec![
        format!(
            "Checked out {} into {dir} ({}); your working copy and its ref are unchanged.",
            crate::fmt::short(s.base),
            plural(s.written, "file")
        ),
        format!("  cd {dir}"),
    ];
    match s.test.as_slice() {
        [] => out.push("  then run the project's tests there".into()),
        cmds => {
            for c in cmds {
                out.push(format!("  {c}"));
            }
        }
    }
    out.push(format!(
        "It is a working copy on {}: `leep status` there shows what the tests changed. Remove it with `rm -rf {dir}`.",
        s.target_ref
    ));
    out
}

/// What a path's status adds in `review show`: where the owners come from
/// is in [`path_state`]; here whether only an identical change carries a
/// verdict to it, and why.
fn carry_note(p: &PathReview) -> String {
    match (p.carry.as_deref(), p.carry_source.as_deref()) {
        (Some("identical"), Some(src)) => format!("; identical-only ({src})"),
        (Some("identical"), None) => "; identical-only".into(),
        _ => String::new(),
    }
}

/// The human view: changeset header and message, requests, per-path
/// status with the diff stat beside each file, how to see the diff.
pub fn show_lines(
    info: &ChangesetInfo,
    requests: &[ReviewRequestEntry],
    st: &ReviewStatusResponse,
    reasons: &[(String, String)],
    stat: &[FileStat],
) -> Vec<String> {
    let cs = &info.changeset;
    let mut out = vec![format!("changeset {}", info.id)];
    let mut by = format!("Author: {}", cs.author);
    if let Some(c) = &info.created_by {
        by.push_str(&format!(" (created by {})", c.principal));
    }
    out.push(by);
    out.push(format!("Date:   {}", utc_time(cs.timestamp)));
    out.push(String::new());
    for line in cs.message.lines() {
        out.push(if line.is_empty() {
            String::new()
        } else {
            format!("    {line}")
        });
    }
    out.push(String::new());
    if requests.is_empty() {
        out.push("No review requests (`leep review request` asks for one).".into());
    }
    for e in requests {
        out.extend(entry_lines(e, None));
    }
    out.push(String::new());
    // The status as `review status` says it, with each path's stat and
    // carry rule beside it.
    let (top, tail) = status_parts(st, None, reasons);
    out.extend(top);
    // Measured as shown, escaped, so the columns line up.
    let width = st
        .paths
        .iter()
        .map(|p| crate::fmt::one_line(p.path.as_str()).chars().count())
        .max()
        .unwrap_or(0);
    for p in &st.paths {
        let (state, why) = path_state(p);
        let delta = stat
            .iter()
            .find(|s| s.path == p.path.as_str())
            .map(stat_word)
            .unwrap_or_default();
        out.push(format!(
            "  {state:<8} {:<width$}  {delta:<11} {why}{}",
            crate::fmt::one_line(p.path.as_str()),
            carry_note(p)
        ));
    }
    if st.paths.is_empty() {
        out.push("  (no changed paths)".into());
    }
    // The reason, origin, refusal and diff lines of `review status`.
    out.extend(tail);
    let (added, removed): (usize, usize) = stat
        .iter()
        .map(|s| (s.added.unwrap_or(0), s.removed.unwrap_or(0)))
        .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    out.push(format!(
        "{} changed, {added} insertion{}(+), {removed} deletion{}(-); `leep review show {} --diff` shows it",
        plural(stat.len(), "file"),
        if added == 1 { "" } else { "s" },
        if removed == 1 { "" } else { "s" },
        crate::fmt::short(info.id)
    ));
    out
}

fn stat_word(s: &FileStat) -> String {
    match (s.added, s.removed) {
        (Some(a), Some(r)) => format!("+{a} -{r}"),
        _ => "binary".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_numbers_are_hash_or_short_digits() {
        assert_eq!(request_number("#12"), Some((12, true)));
        assert_eq!(request_number("12"), Some((12, false)));
        assert_eq!(request_number("1234567"), None);
        assert_eq!(request_number("abc"), None);
        assert_eq!(request_number("#x"), None);
        assert_eq!(request_number(""), None);
    }

    #[test]
    fn binary_files_have_no_line_counts() {
        use leep_core::FileKind::Regular;
        let s = crate::fmt::file_stat("x", None, Some((&[0, 1], Regular)), Some((&[0], Regular)));
        assert_eq!((s.added, s.removed), (None, None));
        assert_eq!(stat_word(&s), "binary");
        let s = crate::fmt::file_stat("x", None, None, Some((b"a\nb\n", Regular)));
        assert_eq!(stat_word(&s), "+2 -0");
    }

    #[test]
    fn the_land_lead_says_what_was_read() {
        let t = |len, truncated, read, waiting| {
            lead_text("main", "4 changesets", len, truncated, read, waiting)
        };
        assert_eq!(
            t(4, false, 0, 0),
            "To land on main: the review state of the 4 changesets it adds could not be read."
        );
        assert_eq!(
            t(4, false, 3, 0),
            "To land on main: of the 4 changesets it adds, the review state of 3 could be read \
             and none of those needs review; that of the other 1 could not be read."
        );
        assert_eq!(
            t(4, false, 3, 1),
            "To land on main: of the 4 changesets it adds, the review state of 3 could be read \
             and 1 of those still needs review; that of the other 1 could not be read."
        );
        assert_eq!(
            t(4, false, 4, 0),
            "To land on main: all 4 changesets it adds are approved."
        );
        assert_eq!(
            t(4, false, 4, 4),
            "To land on main: all 4 changesets it adds still need review (listed below)."
        );
        assert_eq!(
            t(4, false, 4, 1),
            "To land on main: 1 of the 4 changesets it adds still needs review (listed below)."
        );
        let cut =
            |read, waiting| lead_text("main", "more than 64 changesets", 64, true, read, waiting);
        assert_eq!(
            cut(64, 0),
            "To land on main: none of the 64 changesets read needs review, and the land adds \
             older ones that were not read (only 64 are)."
        );
        assert_eq!(
            cut(64, 2),
            "To land on main: 2 of the 64 changesets read still need review, and the land adds \
             older ones that were not read (only 64 are)."
        );
        assert_eq!(
            cut(0, 0),
            "To land on main: the review state of the more than 64 changesets it adds could not \
             be read."
        );
    }

    #[test]
    fn test_hints_follow_root_build_files() {
        assert_eq!(
            test_commands(&["Cargo.toml", "Makefile", "README.md"]),
            ["cargo test --workspace", "make test"]
        );
        assert!(test_commands(&["README.md"]).is_empty());
        let s = Scratch {
            dir: PathBuf::from("/tmp/r"),
            base: ChangesetId(leep_core::Hash::of_blob(b"x")),
            target_ref: "main".into(),
            written: 1,
            test: vec![],
        };
        let lines = scratch_lines(&s);
        assert!(lines[0].contains("into /tmp/r (1 file);"), "{lines:?}");
        assert_eq!(lines[2], "  then run the project's tests there");
        assert!(lines[3].contains("working copy on main"), "{lines:?}");
    }
}
