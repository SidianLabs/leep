//! What this process served or landed for each path, so that a whole file
//! sent without `base` cannot silently replace a newer version of it.
//!
//! `leep_commit_and_land` sends whole files. Without `base` it builds on the
//! head of `target_ref`, so a file another agent changed after this client
//! read it would be replaced by the client's older copy plus its edit, and
//! the other change lost with no conflict. Before such a land each file is
//! compared at that head with the versions this process served
//! (`leep_read_file`, the sides of a conflict report) or landed for the
//! path; one that is newer there than the client's copy refuses the call,
//! force or not. `leep_resolve_and_land` checks the paths it adds to a
//! resolution the same way, at the report's `onto`.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use leep_cli::error::CliError;
use leep_core::api::FileInfo;
use leep_core::{ChangesetId, FileChange, Hash, RepoPath};

use super::{ToolError, ToolOutput, ToolResult};
use crate::Server;

/// Paths remembered. One dropped, the oldest written, is as one never read
/// here: a land of it is not refused, and its answer says it replaced a file
/// this client had not read.
pub(crate) const MAX_KNOWN: usize = 4096;
/// Versions read remembered per path: reads of the path at other
/// revisions, on other refs say, do not soon push out the one read at the
/// head, after which another client's change there would be replaced with
/// only `replaced_unread` to say so.
const READ_KEPT: usize = 16;
/// Versions landed remembered per path: a changeset stopped before landing
/// and landed later is still matched.
const LANDED_KEPT: usize = 4;
/// The most paths `made` holds over all its changesets: the oldest
/// changeset is dropped first.
pub(crate) const MADE_PATHS: usize = 65_536;

/// One version of a file: where this process saw it, and its content
/// (`None`: no file there).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Version {
    pub at: ChangesetId,
    pub content: Option<Hash>,
}

/// How this process saw a version.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum How {
    Read,
    Landed,
}

/// Orders the versions seen in this process: a refusal names the one seen
/// last among those that fit.
static SEEN: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Default, Debug)]
pub(crate) struct Known {
    /// Versions served, each with when, newest last.
    read: Vec<(Version, u64)>,
    /// Versions this process landed, newest last.
    landed: Vec<(Version, u64)>,
}

impl Known {
    fn add(list: &mut Vec<(Version, u64)>, v: Version, kept: usize) {
        list.retain(|x| x.0 != v);
        list.push((v, SEEN.fetch_add(1, Ordering::Relaxed)));
        if list.len() > kept {
            list.remove(0);
        }
    }

    /// Every version kept, the one seen last first.
    fn versions(&self) -> Vec<(Version, How)> {
        let read = self.read.iter().map(|v| (v, How::Read));
        let landed = self.landed.iter().map(|v| (v, How::Landed));
        let mut all: Vec<_> = read.chain(landed).collect();
        all.sort_by_key(|((_, n), _)| std::cmp::Reverse(*n));
        all.into_iter().map(|((v, _), how)| (*v, how)).collect()
    }
}

/// Why a file is refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Why {
    /// It changed at the head since the client's copy.
    Changed,
    /// The head has an older version again: someone put it back after the
    /// version the client saw.
    PutBack,
}

/// What a changeset this process made gives each of its paths (`None`:
/// deleted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Gives(BTreeMap<RepoPath, Option<Hash>>);

impl Gives {
    pub(crate) fn of(changes: &BTreeMap<RepoPath, FileChange>) -> Gives {
        Gives(
            changes
                .iter()
                .map(|(p, c)| {
                    let content = match c {
                        FileChange::Modify { content, .. } => Some(*content),
                        FileChange::Delete => None,
                    };
                    (p.clone(), content)
                })
                .collect(),
        )
    }
}

/// Where the files are compared, for the refusal's ways on.
pub(crate) enum Against<'a> {
    /// The head of the ref a land without `base` goes to.
    Head { target_ref: &'a str },
    /// The `onto` of a conflict report, for the paths a resolution adds.
    Onto { conflict_id: &'a str },
}

/// Common ancestors asked for during one check: the files of one land were
/// mostly read, or landed, at the same few changesets.
type Bases = HashMap<(ChangesetId, ChangesetId), Option<ChangesetId>>;

/// What the check found, for the land to report.
#[derive(Default)]
pub(crate) struct Checked {
    /// Files the land replaces or deletes that this process neither served
    /// nor landed: the answer names them.
    pub unread: Vec<RepoPath>,
}

impl Server {
    /// `leep_read_file` served `path` at `at` with `content`.
    pub(super) fn served(&self, path: &str, at: ChangesetId, content: Hash) {
        let Ok(path) = RepoPath::new(leep_core::path::normalize(path).as_ref()) else {
            return;
        };
        self.served_path(&path, at, Some(content));
    }

    /// A conflict report showed `path` as it is at `at`.
    pub(super) fn served_path(&self, path: &RepoPath, at: ChangesetId, content: Option<Hash>) {
        let mut known = self.known.lock().unwrap();
        let mut k = known.get(path.as_str()).cloned().unwrap_or_default();
        Known::add(&mut k.read, Version { at, content }, READ_KEPT);
        known.insert(path.as_str().to_string(), k);
    }

    /// This process made changeset `id` giving its paths `changes`. They
    /// count once an answer says it landed ([`Server::after_land`]): one
    /// stopped, refused or lost before it did leaves the ref as it was.
    ///
    /// Bounded by changesets and by paths ([`MADE_PATHS`]). A changeset
    /// dropped before its answer came, or one with more paths than the bound,
    /// lands unrecorded: its files are then as ones this client never read,
    /// so a later land of them without `base` is not refused, and its answer
    /// lists them in `replaced_unread`.
    pub(super) fn made(&self, id: ChangesetId, changes: &BTreeMap<RepoPath, FileChange>) {
        if changes.len() > MADE_PATHS {
            return;
        }
        let mut made = self.made.lock().unwrap();
        made.insert(id, Gives::of(changes));
        while made.values().map(|g| g.0.len()).sum::<usize>() > MADE_PATHS {
            made.pop_oldest();
        }
    }

    /// `out`, the answer of a land tool: when it says that a changeset this
    /// process made landed, the client knows each path it gave as it gave
    /// it, whatever call landed it (a repeat, `changeset` with `force`). An
    /// `already_landed` answer names the changeset that landed before in
    /// `changeset`, and where it landed, rebased or not, in `landed`.
    pub(super) fn after_land(&self, out: ToolResult) -> ToolResult {
        let Ok(o) = &out else {
            return out;
        };
        let Some(s) = o.structured.as_ref() else {
            return out;
        };
        if !matches!(
            s["status"].as_str(),
            Some("landed" | "merged" | "already_landed")
        ) {
            return out;
        }
        let id = |k: &str| s[k].as_str()?.parse::<ChangesetId>().ok();
        let made = ["changeset", "landed"]
            .into_iter()
            .filter_map(id)
            .find_map(|m| self.made.lock().unwrap().get(&m).cloned());
        if let (Some(gives), Some(at)) = (made, id("landed")) {
            let mut known = self.known.lock().unwrap();
            for (path, &content) in &gives.0 {
                let mut k = known.get(path.as_str()).cloned().unwrap_or_default();
                Known::add(&mut k.landed, Version { at, content }, LANDED_KEPT);
                known.insert(path.as_str().to_string(), k);
            }
        }
        out
    }

    /// Each of `paths` as the files of `at` have it.
    pub(super) fn files_at<'a>(
        &self,
        at: ChangesetId,
        paths: impl Iterator<Item = &'a RepoPath>,
    ) -> Result<BTreeMap<RepoPath, Option<FileInfo>>, CliError> {
        let mut out = BTreeMap::new();
        for p in paths {
            out.insert(p.clone(), self.file_info(at, p)?);
        }
        Ok(out)
    }

    /// The check before whole files of `changes` replace those of `at`:
    /// refuses when a file there is newer than the client's copy
    /// ([`Server::newer_at`]). `at_files` holds each path's file at `at`.
    /// `unsure` says that an earlier call with these changes got no answer
    /// and may have landed.
    pub(super) fn check_unseen(
        &self,
        at: ChangesetId,
        against: Against<'_>,
        changes: &BTreeMap<RepoPath, FileChange>,
        at_files: &BTreeMap<RepoPath, Option<FileInfo>>,
        unsure: bool,
    ) -> Result<Result<Checked, ToolError>, CliError> {
        let mut checked = Checked::default();
        let mut stale: Vec<(&RepoPath, Version, How, Why)> = Vec::new();
        let mut bases = Bases::new();
        for (path, change) in changes {
            let file = at_files.get(path).cloned().flatten();
            let there = file.as_ref().map(|f| f.content);
            let sent = match change {
                FileChange::Modify { content, .. } => Some(*content),
                FileChange::Delete => None,
            };
            // Already as `at` has it: nothing of it is undone.
            if sent == there {
                continue;
            }
            let known = self.known.lock().unwrap().get(path.as_str()).cloned();
            match known {
                Some(k) => match self.newer_at(&mut bases, at, path, there, k.versions())? {
                    Some((v, how, why)) => stale.push((path, v, how, why)),
                    None if file.is_some()
                        && !k.versions().iter().any(|v| v.0.content == there) =>
                    {
                        checked.unread.push(path.clone())
                    }
                    None => {}
                },
                None if file.is_some() => checked.unread.push(path.clone()),
                None => {}
            }
        }
        if stale.is_empty() {
            return Ok(Ok(checked));
        }
        Ok(Err(ToolError(stale_message(at, &against, &stale, unsure))))
    }

    /// Whether the file `there` at `at` is newer than the client's copy:
    /// the version to name, and why. Decided by history, not by the order
    /// of reading, so a look at an old revision for comparison refuses
    /// nothing.
    ///
    /// - When no version kept is `there`, one that is an older state of the
    ///   file at `at` ([`Server::older_state`]): the file changed since.
    /// - When one is, a version that is not `there`, seen at a changeset in
    ///   `at`'s history, with no version that is `there` seen at it or
    ///   after it: the file was put back after the client saw it. With one
    ///   version kept this costs nothing.
    fn newer_at(
        &self,
        bases: &mut Bases,
        at: ChangesetId,
        path: &RepoPath,
        there: Option<Hash>,
        versions: Vec<(Version, How)>,
    ) -> Result<Option<(Version, How, Why)>, CliError> {
        let (same, other): (Vec<_>, Vec<_>) =
            versions.into_iter().partition(|(v, _)| v.content == there);
        if same.is_empty() {
            return Ok(self
                .older_state(bases, at, path, other)?
                .map(|(v, how)| (v, how, Why::Changed)));
        }
        'other: for (w, how) in other {
            for (m, _) in &same {
                if self.is_ancestor(bases, w.at, m.at)? {
                    continue 'other;
                }
            }
            if self.is_ancestor(bases, w.at, at)? {
                return Ok(Some((w, how, Why::PutBack)));
            }
        }
        Ok(None)
    }

    /// The first of `versions` that is an older state of `path` at `at`:
    /// seen at a changeset in `at`'s history, or at one whose common
    /// ancestor with `at` has that same version (read on a review ref before
    /// the file changed on `main`). A version `at`'s line never had (a file
    /// the client made on another ref) says nothing of it.
    fn older_state(
        &self,
        bases: &mut Bases,
        at: ChangesetId,
        path: &RepoPath,
        versions: Vec<(Version, How)>,
    ) -> Result<Option<(Version, How)>, CliError> {
        for (v, how) in versions {
            let older = match self.base_of(bases, v.at, at)? {
                Some(b) if b == v.at => true,
                Some(b) => self.file_info(b, path)?.map(|f| f.content) == v.content,
                None => false,
            };
            if older {
                return Ok(Some((v, how)));
            }
        }
        Ok(None)
    }

    /// Whether `a` is `b` or in its history.
    fn is_ancestor(
        &self,
        bases: &mut Bases,
        a: ChangesetId,
        b: ChangesetId,
    ) -> Result<bool, CliError> {
        Ok(a == b || self.base_of(bases, a, b)? == Some(a))
    }

    fn base_of(
        &self,
        bases: &mut Bases,
        a: ChangesetId,
        b: ChangesetId,
    ) -> Result<Option<ChangesetId>, CliError> {
        if let Some(base) = bases.get(&(a, b)) {
            return Ok(*base);
        }
        let base = self.client.merge_base(&a, &b)?.base;
        bases.insert((a, b), base);
        Ok(base)
    }

    /// The file at `path` in `id`, if there is one.
    pub(super) fn file_info(
        &self,
        id: ChangesetId,
        path: &RepoPath,
    ) -> Result<Option<FileInfo>, CliError> {
        // The path itself sorts first among the paths it is a prefix of.
        Ok(self
            .client
            .files_page(&id, path.as_str(), Some(1), None)?
            .files
            .into_iter()
            .find(|f| &f.path == path))
    }
}

fn stale_message(
    at: ChangesetId,
    against: &Against<'_>,
    stale: &[(&RepoPath, Version, How, Why)],
    unsure: bool,
) -> String {
    let done = if unsure {
        "this call stored and landed nothing. An earlier call with these changes was sent and \
         its answer was lost, so it may have landed: leep_log with fresh: true shows whether it \
         did. This call was refused"
    } else {
        "nothing was stored or landed"
    };
    let mut out = match against {
        Against::Head { target_ref } => format!(
            "{done}: no `base` was given, so this change would be built on the head of \
             `{target_ref}`, {at}. Each file you send replaces the whole file, and these are \
             newer at that head than the copy this client saw, so landing would undo a change \
             without a conflict:"
        ),
        Against::Onto { .. } => format!(
            "{done}: a resolution builds on the report's `onto`, {at}, and these files you \
             added to it are newer there than the copy this client saw, so landing would undo a \
             change without a conflict:"
        ),
    };
    for (path, v, how, why) in stale {
        let what = match how {
            How::Read => format!("read at {}", v.at),
            How::Landed => format!("landed by this client as {}", v.at),
        };
        let now = match why {
            Why::Changed => "it changed since",
            Why::PutBack => "it was put back to an older version since",
        };
        let _ = write!(out, "\n- {path}: {what}; {now}");
    }
    let reread = format!(
        "Read each file again at {at} with leep_read_file and rev \"{at}\", redo your edit on \
         what it holds now, and call again."
    );
    let other = match against {
        Against::Head { .. } => {
            let mut revs: Vec<ChangesetId> = stale.iter().map(|s| s.1.at).collect();
            revs.dedup();
            match revs.as_slice() {
                [one] => format!(
                    "Or call again with base \"{one}\", the revision you worked from, so that \
                     the server merges your change with what changed since, or reports a \
                     conflict."
                ),
                _ => "Or, for files you worked on at one revision, call again with that \
                      revision as base, so that the server merges your change with what \
                      changed since; these files were seen at different revisions, so send \
                      them in separate calls."
                    .to_string(),
            }
        }
        Against::Onto { conflict_id } => format!(
            "Use the same conflict_id, \"{conflict_id}\". Or leave these files out of \
             `resolutions` and change them afterwards with leep_commit_and_land, with base set \
             to the revision you read them at, so that the server merges."
        ),
    };
    let _ = write!(
        out,
        "\n{reread} {other} force does not pass this check: it is about the content you send, \
         not about other agents' work in progress."
    );
    out
}

/// `out`, the answer of a land, saying that it replaced the files of
/// `unread`: a field `replaced_unread` and a line after the answer. Only
/// for an answer that landed.
pub(crate) fn with_unread(mut out: ToolOutput, unread: &[RepoPath]) -> ToolOutput {
    let landed = out
        .structured
        .as_ref()
        .and_then(|s| s.get("status"))
        .and_then(|s| s.as_str())
        == Some("landed");
    if !landed || unread.is_empty() {
        return out;
    }
    if let Some(s) = out.structured.as_mut().and_then(|s| s.as_object_mut()) {
        let paths: Vec<&str> = unread.iter().map(RepoPath::as_str).collect();
        s.insert("replaced_unread".into(), serde_json::json!(paths));
    }
    out.with_item(Some(unread_note(unread)))
}

fn unread_note(unread: &[RepoPath]) -> String {
    let list: Vec<&str> = unread.iter().map(RepoPath::as_str).collect();
    format!(
        "This land replaced or deleted {} file(s) this client had not read with \
         leep_read_file: {}. No `base` was given, so they were replaced as the head of the \
         target ref had them; if you wrote them without reading them, check that nothing in \
         them was lost.",
        unread.len(),
        list.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> ChangesetId {
        ChangesetId(Hash::of_blob(&[n]))
    }

    #[test]
    fn each_kind_keeps_its_newest_versions() {
        let v = |n| Version {
            at: id(n),
            content: None,
        };
        let mut k = Known::default();
        for n in 0..20 {
            Known::add(&mut k.read, v(n), READ_KEPT);
        }
        for n in 30..36 {
            Known::add(&mut k.landed, v(n), LANDED_KEPT);
        }
        Known::add(&mut k.read, v(40), READ_KEPT);
        let ats: Vec<ChangesetId> = k.versions().iter().map(|v| v.0.at).collect();
        let mut want = vec![id(40), id(35), id(34), id(33), id(32)];
        want.extend((5..20).rev().map(id));
        assert_eq!(ats, want);
    }

    #[test]
    fn the_message_offers_one_base_only_when_one_fits() {
        let p = RepoPath::new("a.txt").unwrap();
        let q = RepoPath::new("b.txt").unwrap();
        let v = |n| Version {
            at: id(n),
            content: None,
        };
        let head = Against::Head {
            target_ref: "review/x",
        };
        let one = stale_message(id(9), &head, &[(&p, v(1), How::Read, Why::Changed)], false);
        assert!(one.starts_with("nothing was stored or landed"), "{one}");
        assert!(one.contains(&format!("base \"{}\"", id(1))), "{one}");
        assert!(one.contains(&format!("a.txt: read at {}", id(1))), "{one}");
        let two = stale_message(
            id(9),
            &head,
            &[
                (&p, v(1), How::Read, Why::Changed),
                (&q, v(2), How::Landed, Why::PutBack),
            ],
            true,
        );
        assert!(two.contains("separate calls"), "{two}");
        assert!(two.contains("may have landed"), "{two}");
        assert!(!two.starts_with("nothing was"), "{two}");
        assert!(two.contains("put back to an older version"), "{two}");
        let onto = stale_message(
            id(9),
            &Against::Onto { conflict_id: "abc" },
            &[(&p, v(1), How::Read, Why::Changed)],
            false,
        );
        assert!(onto.contains("conflict_id, \"abc\""), "{onto}");
        assert!(!onto.contains("base \""), "{onto}");
    }
}
