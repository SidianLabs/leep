//! What this process last served or sent for each path, so that a land
//! without `base` cannot silently replace a newer version of a file.
//!
//! `leep_commit_and_land` sends whole files. Without `base` it builds on the
//! head of `target_ref`, so a file another agent changed after this client
//! read it would be replaced by the client's older copy plus its edit, and
//! the other change lost with no conflict. Before such a land, each file is
//! compared at that head with what this process served (`leep_read_file`)
//! or sent (a changeset it made) for the path; a file that differs from both
//! refuses the call, force or not.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use leep_cli::error::CliError;
use leep_core::{ChangesetId, FileChange, Hash, RepoPath};

use super::{ToolError, ToolOutput, ToolResult};
use crate::Server;

/// Paths remembered. One dropped, the oldest written, is as one never read
/// here: a land of it is not refused, and its answer says it replaced a file
/// this client had not read.
pub(crate) const MAX_KNOWN: usize = 4096;
/// Contents remembered per path among those this process sent: a changeset
/// stopped before landing and landed later with `force` is still matched.
const SENT_KEPT: usize = 4;

/// One version of a file: where this process saw it, and its content
/// (`None`: no file there).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Version {
    pub at: ChangesetId,
    pub content: Option<Hash>,
}

#[derive(Clone, Default, Debug)]
pub(crate) struct Known {
    /// What `leep_read_file` last served.
    read: Option<Version>,
    /// What changesets this process made last gave the path, newest last.
    sent: Vec<Version>,
    /// Whether the newest of the two is `read`.
    read_last: bool,
}

impl Known {
    fn matches(&self, at_head: Option<Hash>) -> bool {
        self.read
            .iter()
            .chain(&self.sent)
            .any(|v| v.content == at_head)
    }

    /// Every version this process saw, newest first.
    fn newest_first(&self) -> Vec<(Version, How)> {
        let read = self.read.map(|r| (r, How::Read));
        let sent = self.sent.iter().rev().map(|s| (*s, How::Sent));
        match self.read_last {
            true => read.into_iter().chain(sent).collect(),
            false => sent.chain(read).collect(),
        }
    }
}

/// How this process saw a version.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum How {
    Read,
    Sent,
}

/// What a changeset this process made gives each of its paths (`None`:
/// deleted).
#[derive(Clone, Debug)]
pub(crate) struct Gives(BTreeMap<RepoPath, Option<Hash>>);

/// What the check found, for the land to report.
#[derive(Default)]
pub(crate) struct Checked {
    /// Files the land replaces or deletes that this process neither served
    /// nor sent: the answer names them.
    pub unread: Vec<RepoPath>,
    /// Each changed path's file at the head, for the kinds a change keeps.
    pub at_head: BTreeMap<RepoPath, Option<leep_core::api::FileInfo>>,
}

impl Server {
    /// `leep_read_file` served `path` at `at` with `content`.
    pub(super) fn served(&self, path: &str, at: ChangesetId, content: Hash) {
        let Ok(path) = RepoPath::new(leep_core::path::normalize(path).as_ref()) else {
            return;
        };
        let mut known = self.known.lock().unwrap();
        let mut k = known.get(path.as_str()).cloned().unwrap_or_default();
        k.read = Some(Version {
            at,
            content: Some(content),
        });
        k.read_last = true;
        known.insert(path.as_str().to_string(), k);
    }

    /// This process made changeset `id` giving its paths `changes`. They
    /// count once an answer says it landed ([`Server::after_land`]): one
    /// stopped, refused or lost before it did leaves the ref as it was.
    pub(super) fn made(&self, id: ChangesetId, changes: &BTreeMap<RepoPath, FileChange>) {
        let gives = changes
            .iter()
            .map(|(p, c)| {
                let content = match c {
                    FileChange::Modify { content, .. } => Some(*content),
                    FileChange::Delete => None,
                };
                (p.clone(), content)
            })
            .collect();
        self.made.lock().unwrap().insert(id, Gives(gives));
    }

    /// `out`, the answer of a land tool: when it says that a changeset this
    /// process made landed, the client knows each path it gave as it gave
    /// it, whatever call landed it (a repeat, `changeset` with `force`).
    pub(super) fn after_land(&self, out: ToolResult) -> ToolResult {
        let Ok(o) = &out else {
            return out;
        };
        let Some(s) = o.structured.as_ref() else {
            return out;
        };
        // `already_landed`: an earlier call of the request landed, maybe
        // with other changes than this call's; only `landed` names it.
        let keys: &[&str] = match s["status"].as_str() {
            Some("landed" | "merged") => &["changeset", "landed"],
            Some("already_landed") => &["landed"],
            _ => return out,
        };
        let id = |k: &str| s[k].as_str()?.parse::<ChangesetId>().ok();
        let made = (keys.iter().copied())
            .filter_map(id)
            .find_map(|m| self.made.lock().unwrap().get(&m).cloned());
        // Where it landed, rebased or not: the version is in that history.
        if let (Some(gives), Some(at)) = (made, id("landed")) {
            self.sent(at, &gives.0);
        }
        out
    }

    fn sent(&self, id: ChangesetId, gives: &BTreeMap<RepoPath, Option<Hash>>) {
        let mut known = self.known.lock().unwrap();
        for (path, &content) in gives {
            let mut k = known.get(path.as_str()).cloned().unwrap_or_default();
            let v = Version { at: id, content };
            k.sent.retain(|s| s.content != content);
            k.sent.push(v);
            if k.sent.len() > SENT_KEPT {
                k.sent.remove(0);
            }
            k.read_last = false;
            known.insert(path.as_str().to_string(), k);
        }
    }

    /// The check before a land without `base` onto `head`: refuses when a
    /// file of `changes` is at `head` other than every version this process
    /// served or sent for it, and one of those versions is an older state
    /// of the file there ([`Server::older_state`]). A version seen only on
    /// another line of history, which `head`'s line never had (a file the
    /// client made on another ref), says nothing of this one: the file is
    /// then as one never read.
    pub(super) fn check_unseen(
        &self,
        head: ChangesetId,
        target_ref: &str,
        changes: &BTreeMap<RepoPath, FileChange>,
    ) -> Result<Result<Checked, ToolError>, CliError> {
        let mut checked = Checked::default();
        let mut stale: Vec<(&RepoPath, Version, How)> = Vec::new();
        for path in changes.keys() {
            let info = self.file_info(head, path)?;
            let at_head = info.as_ref().map(|f| f.content);
            let known = self.known.lock().unwrap().get(path.as_str()).cloned();
            match known {
                Some(k) if k.matches(at_head) => {}
                Some(k) => match self.older_state(head, path, k.newest_first())? {
                    Some((v, how)) => stale.push((path, v, how)),
                    None if info.is_some() => checked.unread.push(path.clone()),
                    None => {}
                },
                None if info.is_some() => checked.unread.push(path.clone()),
                None => {}
            }
            checked.at_head.insert(path.clone(), info);
        }
        if stale.is_empty() {
            return Ok(Ok(checked));
        }
        Ok(Err(ToolError(stale_message(head, target_ref, &stale))))
    }

    /// The newest of `versions` that is an older state of `path` at
    /// `head`: seen at a changeset in `head`'s history, or one whose common
    /// ancestor with `head` has that same version (read on a review ref
    /// before the file changed on `main`).
    fn older_state(
        &self,
        head: ChangesetId,
        path: &RepoPath,
        versions: Vec<(Version, How)>,
    ) -> Result<Option<(Version, How)>, CliError> {
        for (v, how) in versions {
            let older = match self.client.merge_base(&v.at, &head)?.base {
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

    /// The file at `path` in `id`, if there is one.
    pub(super) fn file_info(
        &self,
        id: ChangesetId,
        path: &RepoPath,
    ) -> Result<Option<leep_core::api::FileInfo>, CliError> {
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
    head: ChangesetId,
    target_ref: &str,
    stale: &[(&RepoPath, Version, How)],
) -> String {
    let mut out = format!(
        "nothing was stored or landed: no `base` was given, so this change would be built on \
         the head of `{target_ref}`, {head}. Each file you send replaces the whole file, and \
         these changed at that head since this client last saw them, so landing would undo \
         that change without a conflict:"
    );
    for (path, v, how) in stale {
        let what = match how {
            How::Read => format!("read at {}", v.at),
            How::Sent => format!("last sent by this client in changeset {}", v.at),
        };
        let _ = write!(out, "\n- {path}: {what}; it is different at the head");
    }
    let mut revs: Vec<ChangesetId> = stale.iter().map(|s| s.1.at).collect();
    revs.dedup();
    let base = match revs.as_slice() {
        [one] => format!(
            "Or call again with base \"{one}\", the revision you worked from, so that the \
             server merges your change with what changed since, or reports a conflict."
        ),
        _ => "Or, for files you worked on at one revision, call again with that revision as \
              base, so that the server merges your change with what changed since; these \
              files were seen at different revisions, so send them in separate calls."
            .to_string(),
    };
    let _ = write!(
        out,
        "\nRead each file again at {head} with leep_read_file and rev \"{head}\", redo your \
         edit on what it holds now, and call again. {base} force does not pass this check: \
         it is about the content you send, not about other agents' work in progress."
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
    fn a_path_matches_what_was_read_or_any_recent_send() {
        let (a, b, c) = (
            Hash::of_blob(b"a"),
            Hash::of_blob(b"b"),
            Hash::of_blob(b"c"),
        );
        let mut k = Known {
            read: Some(Version {
                at: id(1),
                content: Some(a),
            }),
            ..Known::default()
        };
        k.sent.push(Version {
            at: id(2),
            content: Some(b),
        });
        assert!(k.matches(Some(a)) && k.matches(Some(b)));
        assert!(!k.matches(Some(c)) && !k.matches(None));
        k.sent.push(Version {
            at: id(3),
            content: None,
        });
        assert!(k.matches(None));
        let ats = |k: &Known| k.newest_first().iter().map(|v| v.0.at).collect::<Vec<_>>();
        assert_eq!(ats(&k), [id(3), id(2), id(1)]);
        k.read_last = true;
        assert_eq!(ats(&k), [id(1), id(3), id(2)]);
    }

    #[test]
    fn the_message_offers_one_base_only_when_one_fits() {
        let p = RepoPath::new("a.txt").unwrap();
        let q = RepoPath::new("b.txt").unwrap();
        let v = |n| Version {
            at: id(n),
            content: None,
        };
        let one = stale_message(id(9), "review/x", &[(&p, v(1), How::Read)]);
        assert!(one.contains(&format!("base \"{}\"", id(1))), "{one}");
        assert!(one.contains(&format!("a.txt: read at {}", id(1))), "{one}");
        let two = stale_message(
            id(9),
            "review/x",
            &[(&p, v(1), How::Read), (&q, v(2), How::Sent)],
        );
        assert!(two.contains("separate calls"), "{two}");
        assert!(
            two.contains(&format!("last sent by this client in changeset {}", id(2))),
            "{two}"
        );
    }
}
