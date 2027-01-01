//! Which overlap notices a command shows (ADR 0096, "The CLI says each
//! notice once"). The server says a notice once per session and server for
//! 30 minutes; the CLI also remembers, per working copy, what it has shown,
//! so a notice is printed when it is new here, never again beside the rows
//! of a command that lists it (`who --overlaps`, `context`), and only when
//! it is about the paths the command is about. One about other paths is
//! held for a later command, not lost.
//!
//! Notices addressed to the reader (a review request naming them, a note
//! on their session's paths; ADR 0096 amendment, "Notices addressed to
//! you") are asked for once per command that did not ask already, at most
//! every [`POLL_EVERY_SECS`], and shown at most [`MAX_ADDRESSED_SHOWN`] at
//! a time, each once per working copy like an overlap.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use leep_core::api::{Notice, REVIEW_REF_NOTICE, REVIEW_REF_PATHS};
use leep_core::ChangesetId;
use serde::{Deserialize, Serialize};

use crate::state::atomic_write_cache;

/// The memory's file in `.leep/`.
pub const FILE: &str = "notices.json";
/// How long a shown notice stays shown. Seeing it again renews it, so an
/// overlap that lasts is said once, not every 30 minutes.
pub const KEEP_SECS: i64 = 24 * 3600;
/// How long a held notice waits for a command it is about.
pub const HOLD_SECS: i64 = 3600;
const MAX_SEEN: usize = 1024;
const MAX_HELD: usize = 64;
/// How often a command asks the server for the notices addressed to its
/// reader when no answer it got carried them.
pub const POLL_EVERY_SECS: i64 = 10;
/// How long to wait before asking again after the ask failed (the server
/// is unreachable, or keeps no sessions), so offline commands stay fast.
pub const POLL_BACKOFF_SECS: i64 = 300;
/// Most addressed notices one command shows; the rest come on later ones.
pub const MAX_ADDRESSED_SHOWN: usize = 3;

/// What a command's notices are about, filled in while it runs; shared by
/// the clones of a client.
#[derive(Clone, Debug, Default)]
pub struct NoticeFocus {
    /// The paths the command is about (`who PATH`, a commit's files);
    /// `None`: everything.
    pub paths: Option<Vec<String>>,
    /// Notices the command printed as rows of its own output.
    pub listed: Vec<Notice>,
    /// [`key`]s of the review requests and notes the command printed.
    pub items: BTreeSet<String>,
}

impl NoticeFocus {
    /// Narrow the command to `paths` (added to any named before). Nothing
    /// is narrowed by an empty list.
    pub fn about(&mut self, paths: impl IntoIterator<Item = String>) {
        let mut paths = paths.into_iter().map(|p| norm(&p)).peekable();
        if paths.peek().is_some() {
            self.paths.get_or_insert_with(Vec::new).extend(paths);
        }
    }

    /// Mark the review requests or notes (`level`, ids) the command
    /// printed: no notice repeats them.
    pub fn list_items(&mut self, level: &str, ids: impl IntoIterator<Item = u64>) {
        self.items
            .extend(ids.into_iter().map(|id| item_key(level, id)));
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
    /// When to ask the server for addressed notices next (unix seconds).
    #[serde(default)]
    next_poll: i64,
    /// Addressed notices the last [`Memory::select`] left for later.
    #[serde(skip)]
    deferred: usize,
}

/// How many of the reader's files the other ref of a `review_ref` notice
/// changes, and those it names. A server sets `count` to all of them
/// within each ref's first 2,000 changed paths; one from before that names up to [`REVIEW_REF_PATHS`] and no total, so a
/// full list from it may be cut.
pub fn review_ref_files(n: &Notice) -> (SharedFiles, Vec<&String>) {
    let t = &n.untrusted;
    let named: Vec<&String> = if t.paths.is_empty() {
        t.path.iter().collect()
    } else {
        t.paths.iter().collect()
    };
    let k = named.len() as u64;
    let total = match n.count {
        Some(c) => SharedFiles::Exactly(c.max(k)),
        None if named.len() >= REVIEW_REF_PATHS => SharedFiles::AtLeast(k),
        None => SharedFiles::Exactly(k),
    };
    (total, named)
}

/// The number of shared files in a `review_ref` notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedFiles {
    Exactly(u64),
    /// From a server that sends no count and named as many as it names.
    AtLeast(u64),
}

impl SharedFiles {
    /// `7 files of yours, 5 named`, `at least 5 files of yours`, `1 file of
    /// yours`, with `named` of them listed.
    pub fn text(self, named: usize) -> String {
        let files = |n: u64| {
            if n == 1 {
                "1 file of yours".to_string()
            } else {
                format!("{n} files of yours")
            }
        };
        match self {
            SharedFiles::Exactly(t) if t > named as u64 => format!("{}, {named} named", files(t)),
            SharedFiles::Exactly(t) => files(t),
            SharedFiles::AtLeast(t) => format!("at least {}", files(t)),
        }
    }

    /// Whether the notice names every shared file.
    pub fn all_named(self, named: usize) -> bool {
        matches!(self, SharedFiles::Exactly(t) if t <= named as u64)
    }
}

/// The key of a review request's or a note's notice.
fn item_key(level: &str, id: u64) -> String {
    serde_json::json!([level, id]).to_string()
}

/// What an overlap notice is about, whatever its level or paths: the other
/// session, the landed changeset, or a crowd's path. A command that lists
/// a subject's row says all there is about it, so no notice repeats it.
fn subject(n: &Notice) -> Option<String> {
    if n.is_addressed() {
        return None;
    }
    if n.level == REVIEW_REF_NOTICE {
        return Some(format!("r:{}", n.untrusted.title));
    }
    match (n.changeset, n.session) {
        (Some(c), _) => Some(format!("c:{c}")),
        (None, Some(s)) => Some(format!("s:{s}")),
        (None, None) => n.untrusted.path.as_ref().map(|p| format!("p:{p}")),
    }
}

/// One overlap, as said once: the level, the other session or the landed
/// changeset, and the other side's path. Not which of my paths the server
/// paired it with (a commit's files are probed first, so that changes from
/// one answer to the next), a crowd's count or the title.
pub fn key(n: &Notice) -> String {
    if let (true, Some(id)) = (n.is_addressed(), n.item) {
        return item_key(&n.level, id);
    }
    let t = &n.untrusted;
    // Another review ref (ADR 0140): which ref, and which files it shares,
    // so a changed set is said again.
    if n.level == REVIEW_REF_NOTICE {
        return serde_json::json!([n.level, t.title, t.paths]).to_string();
    }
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

/// A path as the server reads a declared one ([`declared_path`]):
/// `./src/a/`, `src//a` and `/src/./a` are `src/a`. A form naming the
/// root is `""`, which holds everything.
fn norm(p: &str) -> String {
    let d = leep_core::coord::declared_path(p);
    if leep_core::path::normalize(&d).is_empty() {
        String::new()
    } else {
        d
    }
}

/// `a` equals `b`, or one is a directory holding the other (`""` holds
/// everything).
fn related(a: &str, b: &str) -> bool {
    let (a, b) = (norm(a), norm(b));
    let (a, b) = (a.as_str(), b.as_str());
    let under = |x: &str, dir: &str| {
        dir.is_empty() || x == dir || x.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
    };
    under(a, b) || under(b, a)
}

/// Whether `n` is about one of `paths`: the other side's path (else, for
/// a crowd, mine) equals, holds or lies below one. Not my path the server
/// paired it with: that is often my scope directory, which holds them all.
/// A notice naming no path (a duplicate by wording) is about every command,
/// and so is a `review_ref` one: it is about the whole target ref, and its
/// `path` is only the first file of several.
pub fn is_about(n: &Notice, paths: &[String]) -> bool {
    if n.is_addressed() || n.level == REVIEW_REF_NOTICE {
        // Addressed to the reader, or about the ref, whatever the command
        // is about.
        return true;
    }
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
    /// Forget the held notices `stale` picks, unshown; how many.
    pub fn drop_held(&mut self, mut stale: impl FnMut(&Notice) -> bool) -> usize {
        let before = self.held.len();
        self.held.retain(|(_, n)| !stale(n));
        before - self.held.len()
    }

    /// Take the held notices `skip` picks out of this command's
    /// [`Memory::select`], kept for a later one: give them back with
    /// [`Memory::put_back`] before saving.
    pub fn set_aside(&mut self, mut skip: impl FnMut(&Notice) -> bool) -> Vec<(i64, Notice)> {
        let (aside, keep) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|(_, n)| skip(n));
        self.held = keep;
        aside
    }

    /// Hold again what [`Memory::set_aside`] took, oldest first.
    pub fn put_back(&mut self, aside: Vec<(i64, Notice)>) {
        if aside.is_empty() {
            return;
        }
        let rest = std::mem::replace(&mut self.held, aside);
        self.held.extend(rest);
        self.held.sort_by_key(|(t, _)| *t);
        if self.held.len() > MAX_HELD {
            let drop = self.held.len() - MAX_HELD;
            self.held.drain(..drop);
        }
    }

    /// Whether notices are held for a later command.
    pub fn holds(&self) -> bool {
        !self.held.is_empty()
    }

    /// Whether to ask the server for addressed notices at `now`.
    pub fn poll_due(&self, now: i64) -> bool {
        now >= self.next_poll
    }

    /// The server was asked at `now`, and answered (`ok`) or not.
    pub fn polled(&mut self, now: i64, ok: bool) {
        self.next_poll = now
            + if ok {
                POLL_EVERY_SECS
            } else {
                POLL_BACKOFF_SECS
            };
    }

    /// How many addressed notices the last [`Memory::select`] left for a
    /// later command (past [`MAX_ADDRESSED_SHOWN`]).
    pub fn deferred(&self) -> usize {
        self.deferred
    }

    /// The memory in the control directory `dir`; empty when there is none
    /// or it cannot be read (it is only a filter).
    pub fn load(dir: &Path) -> Memory {
        crate::records::read_plain(&dir.join(FILE), None)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Best effort: a lost write shows a notice again, nothing worse.
    pub fn save(&self, dir: &Path) {
        if let Ok(b) = serde_json::to_vec(self) {
            let _ = atomic_write_cache(&dir.join(FILE), &b);
        }
    }

    /// The notices to print of `fresh`, the ones a command's answers
    /// carried, and of those held before, each once, in the order they
    /// came, held ones first, addressed ones before overlaps. Notices the
    /// command listed are shown already, and so is any notice about a
    /// subject it listed (the other session, landed changeset or crowded
    /// path), at whatever level or path; ones about none of the focus's
    /// paths are held for a later command. Past [`MAX_ADDRESSED_SHOWN`]
    /// addressed notices are left unshown for a later command, which asks
    /// for them again ([`Memory::deferred`] counts them).
    pub fn select(&mut self, fresh: Vec<Notice>, focus: &NoticeFocus, now: i64) -> Vec<Notice> {
        self.seen.retain(|_, t| now - *t < KEEP_SECS);
        self.held.retain(|(t, _)| now - *t < HOLD_SECS);
        self.deferred = 0;
        let mut listed = BTreeSet::new();
        for n in &focus.listed {
            self.seen.insert(key(n), now);
            listed.extend(subject(n));
        }
        for k in &focus.items {
            self.seen.insert(k.clone(), now);
        }
        let mut addressed = 0;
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
            if subject(&n).is_some_and(|s| listed.contains(&s)) {
                self.seen.insert(k, now);
                continue;
            }
            if n.is_addressed() {
                if addressed >= MAX_ADDRESSED_SHOWN {
                    self.deferred += 1;
                    continue;
                }
                addressed += 1;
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
        // Stable: addressed first, each part in the order it came.
        out.sort_by_key(|n| !n.is_addressed());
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

/// Most changesets [`StaleLanded`] asks the server about per command.
pub const MAX_LANDED_CHECKS: usize = 8;

/// Which `landed` notices the working copy has already taken: their
/// changeset is its base, or an ancestor of it (`ancestor(c, base)`, one
/// merge-base each, at most [`MAX_LANDED_CHECKS`]). Such a notice says
/// "sync before you land" about work the copy already holds, as after a
/// `sync` that took it, so it is dropped instead of printed. A check that
/// fails, or one past the cap, keeps the notice.
pub struct StaleLanded<F> {
    base: ChangesetId,
    ancestor: F,
    known: std::collections::HashMap<ChangesetId, bool>,
}

impl<F: FnMut(ChangesetId, ChangesetId) -> Option<bool>> StaleLanded<F> {
    pub fn new(base: ChangesetId, ancestor: F) -> Self {
        StaleLanded {
            base,
            ancestor,
            known: Default::default(),
        }
    }

    /// Whether `n` is a `landed` notice about a changeset the base holds.
    pub fn is_stale(&mut self, n: &Notice) -> bool {
        let Some(c) = n.changeset.filter(|_| n.level == "landed") else {
            return false;
        };
        if c == self.base {
            return true;
        }
        if let Some(&k) = self.known.get(&c) {
            return k;
        }
        let k =
            self.known.len() < MAX_LANDED_CHECKS && (self.ancestor)(c, self.base).unwrap_or(false);
        self.known.insert(c, k);
        k
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::api::NoticeText;

    fn landed(c: ChangesetId) -> Notice {
        Notice {
            changeset: Some(c),
            session: None,
            ..notice("landed", 0, "a.rs", "a.rs")
        }
    }

    fn id(n: u8) -> ChangesetId {
        ChangesetId(leep_core::Hash::of_blob(&[n]))
    }

    /// A `landed` notice about the base, or an ancestor of it, is stale;
    /// other levels, and changesets the base lacks, are not. Each changeset
    /// is asked about once, at most [`MAX_LANDED_CHECKS`] in all, and a
    /// failed check keeps the notice.
    #[test]
    fn landed_notices_the_base_holds_are_stale() {
        let base = id(0);
        let asked = std::cell::RefCell::new(Vec::new());
        let mut st = StaleLanded::new(base, |c, b| {
            assert_eq!(b, base);
            asked.borrow_mut().push(c);
            match c {
                c if c == id(1) => Some(true),
                c if c == id(2) => Some(false),
                _ => None,
            }
        });
        assert!(st.is_stale(&landed(base)));
        assert!(st.is_stale(&landed(id(1))));
        assert!(st.is_stale(&landed(id(1))));
        assert!(!st.is_stale(&landed(id(2))));
        assert!(!st.is_stale(&landed(id(3))), "a failed check keeps it");
        assert!(!st.is_stale(&notice("same_file", 4, "a.rs", "a.rs")));
        assert_eq!(*asked.borrow(), [id(1), id(2), id(3)], "base is local");
        for n in 10..30 {
            st.is_stale(&landed(id(n)));
        }
        assert_eq!(asked.borrow().len(), MAX_LANDED_CHECKS);
    }

    /// Notices set aside are not shown and not marked seen, and are held
    /// again for a later command.
    #[test]
    fn notices_set_aside_come_back_later() {
        let mut m = Memory::default();
        let focus = NoticeFocus {
            paths: Some(vec!["b.rs".into()]),
            ..Default::default()
        };
        assert!(m
            .select(vec![landed(id(1)), landed(id(2))], &focus, 1000)
            .is_empty());
        let aside = m.set_aside(|n| n.changeset == Some(id(1)));
        assert_eq!(aside.len(), 1);
        let shown = m.select(Vec::new(), &all(), 1001);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].changeset, Some(id(2)));
        m.put_back(aside);
        let later = m.select(Vec::new(), &all(), 1002);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].changeset, Some(id(1)));
    }

    /// Dropped held notices are gone, the rest still held.
    #[test]
    fn held_notices_can_be_dropped() {
        let mut m = Memory::default();
        let focus = NoticeFocus {
            paths: Some(vec!["b.rs".into()]),
            ..Default::default()
        };
        assert!(m
            .select(vec![landed(id(1)), landed(id(2))], &focus, 1000)
            .is_empty());
        assert_eq!(m.drop_held(|n| n.changeset == Some(id(1))), 1);
        let shown = m.select(Vec::new(), &all(), 1001);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].changeset, Some(id(2)));
    }

    fn notice(level: &str, session: u64, mine: &str, theirs: &str) -> Notice {
        Notice {
            item: None,
            level: level.into(),
            session: Some(session),
            principal: Some(format!("agent-{session}")),
            changeset: None,
            count: None,
            by: None,
            similarity: None,
            via: None,
            landed_on: None,
            stacked: None,
            untrusted: NoticeText {
                title: "their work".into(),
                path: Some(mine.into()),
                other_path: Some(theirs.into()),
                task_key: None,
                paths: Vec::new(),
            },
        }
    }

    fn all() -> NoticeFocus {
        NoticeFocus::default()
    }

    fn review_ref(other: &str, paths: &[&str]) -> Notice {
        Notice {
            session: None,
            stacked: None,
            untrusted: NoticeText {
                title: other.into(),
                path: Some(paths[0].into()),
                other_path: None,
                paths: paths.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            },
            ..notice(REVIEW_REF_NOTICE, 0, "x", "x")
        }
    }

    /// A `review_ref` notice is about its ref (ADR 0140): two refs on one
    /// path are each said, a listed crowd on that path does not hide them,
    /// and the same ref with another set of paths is said again.
    #[test]
    fn review_ref_notices_are_about_their_ref() {
        let mut m = Memory::default();
        let crowd = Notice {
            session: None,
            count: Some(5),
            ..notice("same_file", 0, "a.txt", "a.txt")
        };
        let focus = NoticeFocus {
            listed: vec![crowd],
            ..Default::default()
        };
        let one = review_ref("review/one", &["a.txt"]);
        let two = review_ref("review/two", &["a.txt"]);
        let shown = m.select(vec![one.clone(), two.clone()], &focus, 100);
        assert_eq!(shown, vec![one.clone(), two]);
        assert!(m.select(vec![one], &all(), 101).is_empty());
        let more = review_ref("review/one", &["a.txt", "b.txt"]);
        assert_eq!(m.select(vec![more.clone()], &all(), 102), vec![more]);
    }

    /// A `review_ref` notice is about the whole target ref: never held for
    /// the command's paths, though its `path` is only the first shared
    /// file.
    #[test]
    fn a_review_ref_notice_is_about_every_command() {
        let n = review_ref("review/one", &["a.txt", "b.txt"]);
        for paths in [
            vec!["b.txt".to_string()],
            vec!["c/d.rs".to_string()],
            vec![],
        ] {
            assert!(is_about(&n, &paths), "{paths:?}");
        }
        let same_file = notice("same_file", 0, "a.txt", "a.txt");
        assert!(!is_about(&same_file, &["b.txt".to_string()]));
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
            listed: vec![a.clone()],
            ..Default::default()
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
        // Paths are read as the server reads declared ones.
        for q in ["src//lib.rs", "./src/lib.rs/", "/src/./lib.rs", "src/"] {
            assert!(is_about(&n, &[q.into()]), "{q}");
        }
        for q in [".", "/./", "./"] {
            assert!(is_about(&n, &[q.into()]), "{q}");
        }
        let odd = notice("same_file", 1, "src", "src//lib.rs");
        assert!(is_about(&odd, &["src/lib.rs".into()]));
        let mut f = NoticeFocus::default();
        f.about(["./src//a/".to_string()]);
        assert_eq!(f.paths.as_deref(), Some(&["src/a".to_string()][..]));
        // An empty list narrows nothing.
        let mut f = NoticeFocus::default();
        f.about(Vec::<String>::new());
        assert!(f.paths.is_none());
    }

    fn addressed(level: &str, id: u64) -> Notice {
        Notice {
            item: Some(id),
            level: level.into(),
            session: None,
            principal: Some("zen-2".into()),
            changeset: None,
            count: None,
            by: None,
            similarity: None,
            via: None,
            landed_on: None,
            stacked: None,
            untrusted: NoticeText {
                title: format!("{level} {id}"),
                path: Some("src/session.rs".into()),
                other_path: Some("src/session.rs".into()),
                task_key: None,
                paths: Vec::new(),
            },
        }
    }

    /// Wave 8: `who --overlaps` listed session 56 as `[claimed]` and the
    /// stderr notice said it again as `[same_file]` on another path of
    /// theirs: one subject, two keys. A listed row covers its subject.
    #[test]
    fn a_listed_session_is_not_said_again_at_another_level_or_path() {
        let mut m = Memory::default();
        let row = notice("claimed", 56, "src", "src/session.rs");
        let other = notice("same_file", 56, "src", "src/cli.rs");
        let elsewhere = notice("same_file", 57, "src", "src/cli.rs");
        let focus = NoticeFocus {
            listed: vec![row],
            ..Default::default()
        };
        let shown = m.select(vec![other.clone(), elsewhere.clone()], &focus, 1);
        assert_eq!(shown, vec![elsewhere]);
        // And it stays said on the next command.
        assert!(m.select(vec![other], &all(), 2).is_empty());
    }

    #[test]
    fn addressed_notices_come_first_once_and_a_few_at_a_time() {
        let mut m = Memory::default();
        let overlap = notice("claimed", 7, "src/a.rs", "src/a.rs");
        let mut fresh = vec![overlap.clone()];
        fresh.extend((1..=5).map(|i| addressed("review_request", i)));
        // Narrowed to other paths: addressed ones are about every command.
        let mut focus = NoticeFocus::default();
        focus.about(["docs".to_string()]);
        let shown = m.select(fresh.clone(), &focus, 10);
        let ids: Vec<_> = shown.iter().map(|n| n.item).collect();
        assert_eq!(ids, vec![Some(1), Some(2), Some(3)]);
        assert_eq!(m.deferred(), 2);
        // The server sends them all again; the two left come now, and the
        // held overlap with them.
        let shown = m.select(fresh.clone(), &all(), 20);
        let ids: Vec<_> = shown.iter().map(|n| n.item).collect();
        assert_eq!(ids, vec![Some(4), Some(5), None]);
        assert_eq!(m.deferred(), 0);
        assert!(m.select(fresh, &all(), 30).is_empty());
        // A note and a request with one id are two notices.
        assert_eq!(m.select(vec![addressed("note", 1)], &all(), 40).len(), 1);
    }

    #[test]
    fn listed_requests_and_notes_are_not_said() {
        let mut m = Memory::default();
        let mut focus = NoticeFocus::default();
        focus.list_items("review_request", [53]);
        focus.list_items("note", [246]);
        let fresh = vec![
            addressed("review_request", 53),
            addressed("note", 246),
            addressed("review_request", 59),
        ];
        let shown = m.select(fresh, &focus, 1);
        assert_eq!(shown, vec![addressed("review_request", 59)]);
    }

    #[test]
    fn asking_is_spaced_and_backs_off_after_a_failure() {
        let mut m = Memory::default();
        assert!(m.poll_due(0));
        m.polled(100, true);
        assert!(!m.poll_due(100 + POLL_EVERY_SECS - 1));
        assert!(m.poll_due(100 + POLL_EVERY_SECS));
        m.polled(200, false);
        assert!(!m.poll_due(200 + POLL_EVERY_SECS));
        assert!(m.poll_due(200 + POLL_BACKOFF_SECS));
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
