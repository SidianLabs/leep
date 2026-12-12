//! Which overlap notices a command shows (ADR 0096, "The CLI says each
//! notice once"). The server says a notice once per session and server for
//! 30 minutes; the CLI also remembers, per working copy, what it has shown,
//! so a notice is printed when it is new here, never again beside the rows
//! of a command that lists it (`who --overlaps`, `context`), and only when
//! it is about the paths the command is about. One about other paths is
//! held for a later command, not lost.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use leep_core::api::Notice;
use serde::{Deserialize, Serialize};

use crate::state::atomic_write;

/// The memory's file in `.leep/`.
pub const FILE: &str = "notices.json";
/// How long a shown notice stays shown. Seeing it again renews it, so an
/// overlap that lasts is said once, not every 30 minutes.
pub const KEEP_SECS: i64 = 24 * 3600;
/// How long a held notice waits for a command it is about.
pub const HOLD_SECS: i64 = 3600;
const MAX_SEEN: usize = 1024;
const MAX_HELD: usize = 64;

/// What a command's notices are about, filled in while it runs; shared by
/// the clones of a client.
#[derive(Clone, Debug, Default)]
pub struct NoticeFocus {
    /// The paths the command is about (`who PATH`, a commit's files);
    /// `None`: everything.
    pub paths: Option<Vec<String>>,
    /// Notices the command printed as rows of its own output.
    pub listed: Vec<Notice>,
}

impl NoticeFocus {
    /// Narrow the command to `paths` (added to any named before). Nothing
    /// is narrowed by an empty list.
    pub fn about(&mut self, paths: impl IntoIterator<Item = String>) {
        let mut paths = paths.into_iter().map(|p| norm(&p).to_string()).peekable();
        if paths.peek().is_some() {
            self.paths.get_or_insert_with(Vec::new).extend(paths);
        }
    }
}

/// What a working copy has shown, and what it holds for later.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Memory {
    /// [`key`] of a notice shown or listed, and when it was last met.
    #[serde(default)]
    seen: BTreeMap<String, i64>,
    /// Notices about other paths than their command's, and when they came.
    #[serde(default)]
    held: Vec<(i64, Notice)>,
}

/// One overlap, as said once: the level, the other session or the landed
/// changeset, and the other side's path. Not which of my paths the server
/// paired it with (a commit's files are probed first, so that changes from
/// one answer to the next), a crowd's count or the title.
pub fn key(n: &Notice) -> String {
    let t = &n.untrusted;
    serde_json::json!([
        n.level,
        n.session,
        n.changeset.map(|c| c.to_string()),
        n.by,
        n.via,
        n.landed_on,
        t.other_path,
        t.task_key,
        // A crowd has no session; its path of mine is all that keys it.
        if n.session.is_none() && n.changeset.is_none() {
            t.path.clone()
        } else {
            None
        }
    ])
    .to_string()
}

fn norm(p: &str) -> &str {
    let p = p.trim_start_matches("./").trim_matches('/');
    if p == "." {
        ""
    } else {
        p
    }
}

/// `a` equals `b`, or one is a directory holding the other (`""` holds
/// everything).
fn related(a: &str, b: &str) -> bool {
    let (a, b) = (norm(a), norm(b));
    let under = |x: &str, dir: &str| {
        dir.is_empty() || x == dir || x.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
    };
    under(a, b) || under(b, a)
}

/// Whether `n` is about one of `paths`: the other side's path (else, for
/// a crowd, mine) equals, holds or lies below one. Not my path the server
/// paired it with: that is often my scope directory, which holds them all.
/// A notice naming no path (a duplicate by wording) is about every command.
pub fn is_about(n: &Notice, paths: &[String]) -> bool {
    let t = &n.untrusted;
    match t.other_path.as_deref().or(t.path.as_deref()) {
        None => true,
        Some(p) => paths.iter().any(|q| related(p, q)),
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Memory {
    /// Whether notices are held for a later command.
    pub fn holds(&self) -> bool {
        !self.held.is_empty()
    }

    /// The memory in the control directory `dir`; empty when there is none
    /// or it cannot be read (it is only a filter).
    pub fn load(dir: &Path) -> Memory {
        std::fs::read(dir.join(FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Best effort: a lost write shows a notice again, nothing worse.
    pub fn save(&self, dir: &Path) {
        if let Ok(b) = serde_json::to_vec(self) {
            let _ = atomic_write(&dir.join(FILE), &b);
        }
    }

    /// The notices to print of `fresh`, the ones a command's answers
    /// carried, and of those held before, each once, in the order they
    /// came, held ones first. Notices the command listed are shown already;
    /// ones about none of the focus's paths are held for a later command.
    pub fn select(&mut self, fresh: Vec<Notice>, focus: &NoticeFocus, now: i64) -> Vec<Notice> {
        self.seen.retain(|_, t| now - *t < KEEP_SECS);
        self.held.retain(|(t, _)| now - *t < HOLD_SECS);
        for n in &focus.listed {
            self.seen.insert(key(n), now);
        }
        let held = std::mem::take(&mut self.held);
        let mut said = BTreeSet::new();
        let mut out = Vec::new();
        let came = held.into_iter().chain(fresh.into_iter().map(|n| (now, n)));
        for (t, n) in came {
            let k = key(&n);
            if !said.insert(k.clone()) {
                continue;
            }
            if let Some(seen) = self.seen.get_mut(&k) {
                *seen = now;
                continue;
            }
            if let Some(paths) = &focus.paths {
                if !is_about(&n, paths) {
                    self.held.push((t, n));
                    continue;
                }
            }
            self.seen.insert(k, now);
            out.push(n);
        }
        if self.held.len() > MAX_HELD {
            let drop = self.held.len() - MAX_HELD;
            self.held.drain(..drop);
        }
        if self.seen.len() > MAX_SEEN {
            let mut by_age: Vec<(i64, String)> =
                self.seen.iter().map(|(k, t)| (*t, k.clone())).collect();
            by_age.sort();
            for (_, k) in by_age.into_iter().take(self.seen.len() - MAX_SEEN) {
                self.seen.remove(&k);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::api::NoticeText;

    fn notice(level: &str, session: u64, mine: &str, theirs: &str) -> Notice {
        Notice {
            level: level.into(),
            session: Some(session),
            principal: Some(format!("agent-{session}")),
            changeset: None,
            count: None,
            by: None,
            similarity: None,
            via: None,
            landed_on: None,
            untrusted: NoticeText {
                title: "their work".into(),
                path: Some(mine.into()),
                other_path: Some(theirs.into()),
                task_key: None,
            },
        }
    }

    fn all() -> NoticeFocus {
        NoticeFocus::default()
    }

    #[test]
    fn a_notice_is_shown_once_per_working_copy() {
        let mut m = Memory::default();
        let a = notice("claimed", 7, "src/a.rs", "src/a.rs");
        let b = notice("same_file", 8, "src", "src/b.rs");
        let first = m.select(vec![a.clone(), b.clone(), a.clone()], &all(), 100);
        assert_eq!(first, vec![a.clone(), b.clone()]);
        // The server says them again (another server, a new session, 30
        // minutes later), paired with another path of mine: still said.
        let mut again = a.clone();
        again.untrusted.path = Some("src".into());
        assert!(m.select(vec![again, b.clone()], &all(), 200).is_empty());
        // A higher level is news.
        let up = notice("claimed", 8, "src", "src/b.rs");
        assert_eq!(m.select(vec![up.clone()], &all(), 300), vec![up]);
    }

    #[test]
    fn met_again_keeps_it_said_and_it_comes_back_after_a_quiet_day() {
        let mut m = Memory::default();
        let a = notice("claimed", 7, "src/a.rs", "src/a.rs");
        assert_eq!(m.select(vec![a.clone()], &all(), 0).len(), 1);
        assert!(m.select(vec![a.clone()], &all(), KEEP_SECS - 1).is_empty());
        // Renewed by the last meeting, so still said a day after the first.
        assert!(m.select(vec![a.clone()], &all(), KEEP_SECS + 10).is_empty());
        let later = 3 * KEEP_SECS;
        assert_eq!(m.select(vec![a.clone()], &all(), later), vec![a]);
    }

    #[test]
    fn listed_notices_are_not_said_again() {
        let mut m = Memory::default();
        let a = notice("claimed", 7, "src/a.rs", "src/a.rs");
        let b = notice("near", 9, "src/a.rs", "src/c.rs");
        let focus = NoticeFocus {
            paths: None,
            listed: vec![a.clone()],
        };
        assert_eq!(m.select(vec![a.clone(), b.clone()], &focus, 1), vec![b]);
        assert!(m.select(vec![a], &all(), 2).is_empty());
    }

    #[test]
    fn notices_about_other_paths_wait_for_a_command_about_them() {
        let mut m = Memory::default();
        let mcp = notice("claimed", 3, "crates", "crates/mcp/x.rs");
        let cli = notice("claimed", 4, "crates", "crates/cli/y.rs");
        let mut focus = NoticeFocus::default();
        focus.about(["./crates/cli/".to_string()]);
        let shown = m.select(vec![mcp.clone(), cli.clone()], &focus, 10);
        assert_eq!(shown, vec![cli]);
        // Held, not lost: the next command about everything says it.
        assert_eq!(m.select(vec![], &all(), 20), vec![mcp.clone()]);
        assert!(m.select(vec![mcp], &all(), 30).is_empty());
    }

    #[test]
    fn held_notices_expire() {
        let mut m = Memory::default();
        let mcp = notice("claimed", 3, "crates", "crates/mcp/x.rs");
        let mut focus = NoticeFocus::default();
        focus.about(["docs".to_string()]);
        assert!(m.select(vec![mcp], &focus, 0).is_empty());
        assert!(m.select(vec![], &all(), HOLD_SECS + 1).is_empty());
    }

    #[test]
    fn what_a_notice_is_about() {
        let n = notice("same_file", 1, "src", "src/lib.rs");
        assert!(is_about(&n, &["src/lib.rs".into()]));
        assert!(is_about(&n, &["src".into()]));
        assert!(is_about(&n, &["".into()]));
        assert!(!is_about(&n, &["docs".into()]));
        // My scope directory holds the command's path; theirs does not.
        assert!(!is_about(&n, &["src/main.rs".into()]));
        // A sibling sharing a prefix is not inside.
        let m = notice("same_file", 1, "srcx/a", "srcx/a");
        assert!(!is_about(&m, &["src".into()]));
        let mut dup = notice("possible_duplicate", 2, "", "");
        dup.untrusted.path = None;
        dup.untrusted.other_path = None;
        assert!(is_about(&dup, &["docs".into()]));
        // An empty list narrows nothing.
        let mut f = NoticeFocus::default();
        f.about(Vec::<String>::new());
        assert!(f.paths.is_none());
    }

    #[test]
    fn memory_round_trips_and_a_bad_file_is_empty() {
        let dir = std::env::temp_dir().join(format!("leep-notices-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut m = Memory::default();
        let a = notice("claimed", 7, "src/a.rs", "src/a.rs");
        m.select(vec![a.clone()], &all(), now());
        m.save(&dir);
        let mut back = Memory::load(&dir);
        assert!(back.select(vec![a.clone()], &all(), now()).is_empty());
        std::fs::write(dir.join(FILE), b"{not json").unwrap();
        assert_eq!(Memory::load(&dir).select(vec![a], &all(), now()).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
