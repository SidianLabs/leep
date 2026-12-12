//! `leep review show`: one view of a change under review, so a reviewer
//! does not piece it together from `review inbox`, `show`, `review status`
//! and `diff`.

use clap::Args;
use leep_core::api::{ChangesetInfo, PathReview, ReviewRequestEntry, ReviewStatusResponse};
use serde::Serialize;

use super::diff::{diff_items, Item, PathFilter};
use super::review::{path_state, status_lines};
use super::review_request::entry_lines;
use super::{print_json, Remote};
use crate::error::{ErrorKind, Result};
use crate::fmt::{plural, utc_time, FileStat};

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
    /// Only this file or directory (a repository path); repeat for more.
    /// Limits the paths, the stat and `--diff`.
    #[arg(long = "path", value_name = "PATH")]
    pub path: Vec<String>,
    /// Only these paths: `leep review show N --diff -- PATH...`.
    #[arg(last = true, value_name = "PATH")]
    pub paths: Vec<String>,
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
}

/// A request number: `#N`, or digits short enough not to be meant as a
/// changeset prefix first.
fn request_number(id: &str) -> Option<(u64, bool)> {
    if let Some(n) = id.strip_prefix('#') {
        return n.parse().ok().map(|n| (n, true));
    }
    (id.len() <= 6 && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        .then(|| id.parse().ok().map(|n| (n, false)))
        .flatten()
}

pub fn show(r: &Remote, args: &ShowArgs) -> Result<i32> {
    let asked = match request_number(&args.id) {
        Some((n, sure)) => match r.client.review_request(n) {
            Ok(e) => Some(e),
            Err(e) if !sure && e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        },
        None => None,
    };
    let id = match &asked {
        Some(e) => e.request.changeset,
        None => r.resolve(&args.id)?,
    };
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
    let all_paths = st.paths.len();
    st.paths.retain(|p| filter.matches(p.path.as_str()));
    let parent = info.changeset.parents.first().copied();
    let resp = filter.apply(r.client.diff(parent.as_ref(), &id, None)?);
    let items = diff_items(r, &resp)?;
    let stat: Vec<FileStat> = items.iter().map(Item::stat).collect();
    let diff = args
        .diff
        .then(|| items.iter().map(Item::text).collect::<String>());
    if r.json {
        print_json(&Out {
            changeset: &info,
            requests: &requests,
            status: &st,
            stat: &stat,
            diff,
        })?;
        return Ok(0);
    }
    let mut lines = show_lines(&info, &requests, &st, &stat);
    if !filter.is_empty() {
        lines.push(format!(
            "(showing {} of {} changed paths: {})",
            st.paths.len(),
            all_paths,
            filter.0.join(" ")
        ));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    if let Some(d) = diff {
        out.push('\n');
        out.push_str(&crate::term::diff(&d));
    }
    crate::term::page(&out, false)?;
    Ok(0)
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
    let lines = status_lines(st);
    out.push(lines[0].clone());
    let width = st
        .paths
        .iter()
        .map(|p| p.path.as_str().chars().count())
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
            p.path.as_str(),
            carry_note(p)
        ));
    }
    if st.paths.is_empty() {
        out.push("  (no changed paths)".into());
    }
    // The origin, refusal and diff lines of `review status`.
    out.extend(lines.into_iter().skip(1 + st.paths.len().max(1)));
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
}
