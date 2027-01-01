//! Overlap notices and duplicate flags (ADR 0096): what an agent should know
//! about other live work before it lands.
//!
//! Levels, lowest first: `near` (same directory), `same_file` (the same
//! path, or a directory holding it), `claimed` (another session's claim
//! covers my path), `possible_duplicate` (same task key, a title and
//! approach much like mine, or one sharing most of its telling words) and `landed` (a change touching my paths landed
//! on my target ref since my base). Path levels come from one
//! [`CoordStore::near_paths`] call on the `(repo_id, path)` index; `landed`
//! walks at most [`LANDED_WINDOW`] changesets of the target ref's first-parent
//! chain; duplicates read at most [`DUPLICATE_CANDIDATES`] recent sessions.
//!
//! Everything here is advisory and bounded. Nothing a land decides reads
//! it; in-band notices are computed within [`NOTICE_BOUND`] and dropped (and
//! counted) past it, so a slow coordination store costs an answer its
//! notices, never its time. Each notice is said once per session and
//! [`SEEN_TTL_SECS`] (per server), and again when it comes to stop a land
//! of a file it did not stop before; at most [`MAX_NOTICES`] per answer
//! besides those that stop one.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use leep_core::api::{path_stops_land, Notice, NoticeText, OverlapsResponse};
use leep_core::changeset::EXTRA_AGENT_SESSION;
use leep_core::coord::{
    ancestors, parent_dir, paths_overlap, NearQuery, NoticeLevel, PathKind, Session, SessionFilter,
    SessionOrigin, SessionState,
};
use leep_core::heap_size::{btree_nodes, hash_table, heap, heap_of};
use leep_core::store::unix_now;
use leep_core::{Changeset, ChangesetId, Error, RepoPath, Result};

use crate::Repo;

/// Most notices one answer carries, besides every one that stops a land
/// of the request's files (the pre-flight check, ADR 0096 amendment).
pub const MAX_NOTICES: usize = 3;
/// Most overlaps `GET /v1/sessions/{id}/overlaps` lists.
pub const MAX_OVERLAPS: usize = 50;
/// How long before an answer's deadline the stacked marks stop, so the
/// notices themselves are never lost to them.
const MARK_MARGIN: Duration = Duration::from_millis(10);
/// How long an answer waits for its notices; past it they are left out.
pub const NOTICE_BOUND: Duration = Duration::from_millis(150);
/// How long each part of `GET /v1/sessions/{id}/overlaps` may take: a
/// question asked on purpose, so looser than [`NOTICE_BOUND`].
pub const OVERLAPS_BOUND: Duration = Duration::from_secs(2);
/// A notice said to a session is not said again for this long.
pub const SEEN_TTL_SECS: i64 = 30 * 60;
/// A scope change this soon after a notice counts as following it.
pub const FOLLOW_WINDOW_SECS: i64 = 10 * 60;
/// Most of a session's paths probed per answer: the paths of the request
/// first, then claims, scope and touched paths.
pub const MAX_PROBED_PATHS: usize = 128;
/// Most rows one range scan of `near_paths` returns, and in all.
pub const PER_RANGE: usize = 64;
pub const NEAR_LIMIT: usize = 512;
/// More sessions than this on one of my paths make it crowded: one notice
/// with a count instead of one each (design D.3, the hot-path rule).
pub const HOT_SESSIONS: usize = 50;
/// The default of `--default-ref`: the ref a session that names none is
/// taken to land on, for `landed`.
pub const DEFAULT_TARGET_REF: &str = "main";
/// Changesets of the target ref walked for `landed`.
pub const LANDED_WINDOW: usize = 64;
/// The session's own changesets walked to find what it is based on.
pub const OWN_WALK: usize = 32;
/// Most recent active declared sessions compared for a similar intent.
pub const DUPLICATE_CANDIDATES: usize = 200;
/// Landed sessions of one task key read per answer (to tell a duplicate's
/// land), and live ones (the duplicates, with room for the asking session
/// and its own restarts).
pub const KEY_SESSIONS: usize = 64;
pub const KEY_LIVE_SESSIONS: usize = 2 * DUPLICATE_BY_KEY;
/// Most sessions of one task key flagged.
pub const DUPLICATE_BY_KEY: usize = 20;
/// Trigram similarity (percent) of two intents from which they are flagged.
pub const SIMILAR_PERCENT: u32 = 60;
/// Intents shorter than this (normalized, in bytes) are never compared:
/// two three-word titles agree too easily.
pub const MIN_INTENT_BYTES: usize = 16;
/// Telling words two intents must share to be flagged by wording when
/// their trigrams are not alike enough (`by: words`).
pub const MIN_SHARED_WORDS: usize = 3;
/// Shared telling words, as a percent of the smaller intent's, from which
/// two intents are flagged `by: words`.
pub const SHARED_WORDS_PERCENT: u32 = 50;
/// Words that tell nothing about which task an intent is: function
/// words, the verbs every change uses, Leep's own areas and the nouns of
/// any change to code. Two intents sharing only these are not alike.
const PLAIN_WORDS: &[&str] = &[
    "a",
    "about",
    "after",
    "all",
    "also",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "before",
    "but",
    "by",
    "can",
    "do",
    "does",
    "each",
    "for",
    "from",
    "get",
    "has",
    "have",
    "how",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "make",
    "more",
    "new",
    "no",
    "not",
    "of",
    "on",
    "one",
    "only",
    "or",
    "other",
    "our",
    "out",
    "same",
    "so",
    "some",
    "than",
    "that",
    "the",
    "their",
    "them",
    "then",
    "there",
    "these",
    "they",
    "this",
    "to",
    "too",
    "up",
    "use",
    "using",
    "via",
    "was",
    "we",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "why",
    "will",
    "with",
    "without",
    "would",
    "you",
    "your",
    "add",
    "allow",
    "change",
    "clean",
    "cleanup",
    "ensure",
    "fix",
    "handle",
    "implement",
    "improve",
    "keep",
    "let",
    "move",
    "remove",
    "rename",
    "return",
    "show",
    "support",
    "tidy",
    "update",
    "bug",
    "case",
    "code",
    "crate",
    "error",
    "file",
    "function",
    "issue",
    "module",
    "src",
    "test",
    "thing",
    "type",
    "work",
    "core",
    "store",
    "meta",
    "derive",
    "server",
    "cli",
    "git",
    "mcp",
    "doc",
    "docs",
    "ci",
    "build",
    "leep",
    "rs",
    "md",
];
/// Longest title repeated in a notice.
pub const NOTICE_TITLE_BYTES: usize = 80;
/// Sessions whose said notices are remembered, and notices per session.
const MAX_SEEN_SESSIONS: usize = 100_000;
const MAX_SEEN_PER_SESSION: usize = 64;
/// The memory is purged of expired entries this often, and when it is full
/// at most once per the second time.
const PURGE_EVERY_SECS: i64 = 300;
const PURGE_FULL_EVERY_SECS: i64 = 60;
/// Sessions whose `landed` answer is kept until the ref or head moves, the
/// session ends, or it is not asked for again for [`SEEN_TTL_SECS`].
const MAX_LANDED_CACHE: usize = 10_000;

/// Which notices an answer carries: the lowest level wanted, the request's
/// own paths (probed first), and whether to compare intents for
/// duplicates by wording. Duplicates by task key are looked for on every
/// answer (one indexed listing), so the first of a pair hears of the
/// second on its next create, land or notice read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeAsk {
    pub min: NoticeLevel,
    pub focus: Vec<String>,
    pub duplicates: bool,
    /// Also every notice that stops a land of a `focus` file, said before
    /// or not (`Leep-Notice-Stops: all`): a client deciding a land on them
    /// must not miss one because a context pack or an earlier answer
    /// already listed its session. One that stops whatever the files (a
    /// duplicate) is said once, and again for the `changeset` it was said
    /// for: a create that is repeated must not lose its stop.
    pub stops: bool,
    /// The changeset the request created, if any.
    pub changeset: Option<ChangesetId>,
}

impl Default for NoticeAsk {
    /// `same_file` and up, the design's default minimum (F.3).
    fn default() -> Self {
        NoticeAsk {
            min: NoticeLevel::SameFile,
            focus: Vec::new(),
            duplicates: false,
            stops: false,
            changeset: None,
        }
    }
}

/// The `Leep-Notices` header: `None` for `off`; a value not known is the
/// default.
pub fn ask_from_header(v: Option<&str>) -> Option<NoticeAsk> {
    match v.map(str::trim) {
        Some("off") => None,
        Some(l) => Some(NoticeAsk {
            min: NoticeLevel::parse(l).unwrap_or(NoticeLevel::SameFile),
            ..Default::default()
        }),
        None => Some(NoticeAsk::default()),
    }
}

/// One overlap found, before ranking and deduplication.
#[derive(Clone, Debug)]
pub struct Found {
    pub level: NoticeLevel,
    /// Stable within a session: the other session (`session:ID`), the
    /// landed changeset or the crowded path.
    pub key: String,
    pub notice: Notice,
    /// My path it is about, and whether I declared it (scope or claim),
    /// so a later scope change can be counted as following it.
    pub mine: Option<(String, bool)>,
    /// `landed`: the landed changeset's `agent.session` and the principal
    /// that created it (through server rebases), when known, to tell a
    /// duplicate's land.
    pub landed_by: Option<(String, Option<String>)>,
    /// `landed`: the paths of mine the changeset changed itself, so the
    /// notice can name the one a request changes.
    pub landed_paths: Vec<String>,
    /// The files of the request (or the session's touched files) this
    /// notice stops a land of ([`Notice::stops_land`]): it is said again
    /// when it comes to stop one it did not stop before.
    pub stops_on: Vec<String>,
}

/// A session's `landed` walk, as far as it got: of the target ref at
/// `tip`, for the session's `head`.
#[derive(Clone)]
struct LandedWalk {
    tip: ChangesetId,
    head: Option<ChangesetId>,
    bases: BTreeSet<ChangesetId>,
    own: BTreeSet<ChangesetId>,
    /// The next changeset to read; `None` once done.
    at: Option<ChangesetId>,
    walked: usize,
    found: Vec<Found>,
}

impl LandedWalk {
    /// `w`'s base, walked again from the ref's new `tip`.
    fn restart(w: LandedWalk, tip: ChangesetId) -> Self {
        LandedWalk {
            tip,
            at: Some(tip),
            walked: 0,
            found: Vec::new(),
            ..w
        }
    }
}

/// Reads a first-parent chain newest first, a batch at a time: each read
/// also asks for the ancestors the store's skiplists name (ADR 0030).
struct ChainReader {
    ahead: crate::prefetch::ReadAhead,
}

impl ChainReader {
    fn new() -> Self {
        ChainReader {
            ahead: crate::prefetch::ReadAhead::new(false).walking_down(),
        }
    }

    /// Changeset `id`, reading ahead up to `want` more of the chain.
    async fn read(&mut self, repo: &Repo, id: ChangesetId, want: usize) -> Result<Changeset> {
        let at = self.ahead.known_generation(repo, id).unwrap_or(u64::MAX);
        self.ahead.ensure(repo, &[id], at, want.max(1)).await;
        match self.ahead.take(id).0 {
            Some(cs) => Ok(cs),
            None => repo.get_changeset(id).await,
        }
    }
}

struct Seen {
    key: String,
    level: NoticeLevel,
    /// Files it was said to stop a land of.
    stopped_on: Vec<String>,
    /// The changeset it was first said to stop whatever its files.
    stopped: Option<ChangesetId>,
    at: i64,
    mine: Option<(String, bool)>,
    followed: bool,
}

impl Seen {
    fn fresh(&self, now: i64) -> bool {
        now - self.at < SEEN_TTL_SECS
    }
}

/// The notices said, by session id.
#[derive(Default)]
struct SeenSessions {
    by_id: HashMap<u64, Vec<Seen>>,
    /// When it was last purged of expired entries.
    purged: i64,
    /// What the lists in `by_id` hold on the heap, kept as they change so
    /// that a session's end can take its part off the gauge.
    lists: usize,
}

fn string_heap(s: &String) -> usize {
    heap(s.capacity())
}

fn option_heap(s: &Option<String>) -> usize {
    s.as_ref().map_or(0, string_heap)
}

fn strings_heap(v: &Vec<String>) -> usize {
    heap_of::<String>(v.capacity()) + v.iter().map(string_heap).sum::<usize>()
}

fn notice_heap(n: &Notice) -> usize {
    let t = &n.untrusted;
    string_heap(&n.level)
        + [&n.principal, &n.by, &n.via, &n.landed_on, &n.stacked]
            .into_iter()
            .map(option_heap)
            .sum::<usize>()
        + string_heap(&t.title)
        + [&t.path, &t.other_path, &t.task_key]
            .into_iter()
            .map(option_heap)
            .sum::<usize>()
        + strings_heap(&t.paths)
}

fn found_heap(f: &Found) -> usize {
    string_heap(&f.key)
        + notice_heap(&f.notice)
        + f.mine.as_ref().map_or(0, |(p, _)| string_heap(p))
        + f.landed_by
            .as_ref()
            .map_or(0, |(s, p)| string_heap(s) + option_heap(p))
        + strings_heap(&f.landed_paths)
        + strings_heap(&f.stops_on)
}

impl Seen {
    fn heap(&self) -> usize {
        string_heap(&self.key)
            + strings_heap(&self.stopped_on)
            + self.mine.as_ref().map_or(0, |(p, _)| string_heap(p))
    }
}

impl LandedWalk {
    fn heap(&self) -> usize {
        btree_nodes::<ChangesetId, ()>(self.bases.len())
            + btree_nodes::<ChangesetId, ()>(self.own.len())
            + heap_of::<Found>(self.found.capacity())
            + self.found.iter().map(found_heap).sum::<usize>()
    }
}

/// What one session's list of said notices holds on the heap.
fn list_heap(v: &[Seen], capacity: usize) -> usize {
    heap_of::<Seen>(capacity) + v.iter().map(Seen::heap).sum::<usize>()
}

impl SeenSessions {
    /// What it holds: its table's room as `capacity()` reports it (which
    /// deleted slots can lower until the next purge shrinks it) and the
    /// lists.
    fn bytes(&self) -> usize {
        hash_table::<(u64, Vec<Seen>)>(self.by_id.capacity()) + self.lists
    }

    /// Take `session`'s list out, and its part of [`SeenSessions::lists`].
    fn take(&mut self, session: u64) -> Vec<Seen> {
        let v = self.by_id.remove(&session).unwrap_or_default();
        self.lists -= list_heap(&v, v.capacity());
        v
    }

    /// Put `session`'s list in, counted.
    fn put(&mut self, session: u64, v: Vec<Seen>) {
        self.lists += list_heap(&v, v.capacity());
        if let Some(old) = self.by_id.insert(session, v) {
            self.lists -= list_heap(&old, old.capacity());
        }
    }

    /// Forget what expired at `now` if the last purge is `every` seconds
    /// old, and give the room back. A purge walks every entry under the lock.
    fn purge(&mut self, now: i64, every: i64) {
        if now - self.purged < every {
            return;
        }
        self.purged = now;
        self.by_id.retain(|_, v| {
            v.retain(|s| s.fresh(now));
            !v.is_empty()
        });
        self.by_id.shrink_to(2 * self.by_id.len());
        self.lists = self
            .by_id
            .values()
            .map(|v| list_heap(v, v.capacity()))
            .sum();
    }

    /// Remember that those of `picked` that stop whatever the files were
    /// said to `session` for `made`.
    fn say_for(&mut self, session: u64, made: Option<ChangesetId>, picked: &[Found]) {
        let whole = |f: &&Found| f.stops_on.iter().any(String::is_empty);
        if made.is_none() || !picked.iter().any(|f| whole(&f)) {
            return;
        }
        for s in self.by_id.get_mut(&session).into_iter().flatten() {
            if s.stopped.is_none() && picked.iter().filter(whole).any(|f| f.key == s.key) {
                s.stopped = made;
            }
        }
    }

    /// The keys of the notices said to `session` to stop `made` whatever
    /// its files.
    fn said_for(&self, session: u64, made: Option<ChangesetId>) -> Vec<String> {
        let seen = self.by_id.get(&session).into_iter().flatten();
        seen.filter(|s| made.is_some() && s.stopped == made)
            .map(|s| s.key.clone())
            .collect()
    }

    /// The first `max` of `found` (ranked) not said to `session` lately,
    /// marked said at `now`, and beyond `max` every one that stops a land
    /// of a file it did not stop before (`stops_on`): a pre-flight check
    /// hears every reason to stop in one answer.
    fn pick(&mut self, session: u64, found: Vec<Found>, max: usize, now: i64) -> Vec<Found> {
        self.purge(now, PURGE_EVERY_SECS);
        let mut seen = self.take(session);
        seen.retain(|s| s.fresh(now));
        let mut out = Vec::new();
        // Only the best-ranked overlaps are ever considered, and an
        // unexpired entry is never dropped: a session with more overlaps
        // than its memory holds hears the first ones once, not in a loop.
        for f in found.into_iter().take(MAX_SEEN_PER_SESSION) {
            let earlier = seen.iter().position(|s| s.key == f.key);
            // Files it stops a land of that it was not said to stop.
            let stops_anew = f
                .stops_on
                .iter()
                .any(|p| earlier.is_none_or(|i| !seen[i].stopped_on.contains(p)));
            if out.len() >= max && !stops_anew {
                continue;
            }
            // Another session is said once at a level; again only if it
            // comes back higher (near, then a claim on my file), or comes
            // to stop a land of another file (a scope it was said at, then
            // my file).
            let (mut level, mut stopped_on, mut stopped) = (f.level, Vec::new(), None);
            match earlier {
                Some(i) if seen[i].level >= f.level && !stops_anew => continue,
                Some(i) => {
                    let e = seen.remove(i);
                    level = level.max(e.level);
                    (stopped_on, stopped) = (e.stopped_on, e.stopped);
                }
                None if seen.len() >= MAX_SEEN_PER_SESSION => continue,
                None => {}
            }
            for p in &f.stops_on {
                if !stopped_on.contains(p) && stopped_on.len() < MAX_PROBED_PATHS {
                    stopped_on.push(p.clone());
                }
            }
            seen.push(Seen {
                key: f.key.clone(),
                level,
                stopped_on,
                stopped,
                at: now,
                mine: f.mine.clone(),
                followed: false,
            });
            out.push(f);
        }
        if seen.is_empty() {
            // Nothing to remember: no entry, so quiet sessions cost nothing.
            return out;
        }
        if self.by_id.len() >= MAX_SEEN_SESSIONS {
            // Full: forget what expired, at most once a minute; if still
            // full, say nothing new rather than repeat on every call.
            self.purge(now, PURGE_FULL_EVERY_SECS);
            if self.by_id.len() >= MAX_SEEN_SESSIONS {
                metrics::counter!("leep_notices_omitted_total", "reason" => "full").increment(1);
                return Vec::new();
            }
        }
        self.put(session, seen);
        out
    }
}

/// What a server remembers about notices, shared by a repository's clones.
#[derive(Default)]
pub struct NoticeState {
    seen: Mutex<SeenSessions>,
    landed: Mutex<LandedWalks>,
}

/// Session id to its `landed` walk (target head, session head, what it
/// found) and when it was kept.
#[derive(Default)]
struct LandedWalks {
    by_id: HashMap<u64, (LandedWalk, i64)>,
    /// What the walks own on the heap, kept as they change.
    walks: usize,
}

impl LandedWalks {
    fn get(&self, session: u64) -> Option<LandedWalk> {
        self.by_id.get(&session).map(|(w, _)| w.clone())
    }

    fn keep(&mut self, session: u64, w: &LandedWalk, now: i64) {
        if self.by_id.len() >= MAX_LANDED_CACHE && !self.by_id.contains_key(&session) {
            self.by_id.clear();
            self.walks = 0;
        }
        let w = w.clone();
        self.walks += w.heap();
        if let Some((old, _)) = self.by_id.insert(session, (w, now)) {
            self.walks -= old.heap();
        }
    }

    fn forget(&mut self, session: u64) {
        if let Some((w, _)) = self.by_id.remove(&session) {
            self.walks -= w.heap();
        }
    }

    /// Forget the walks not kept again for [`SEEN_TTL_SECS`]: their
    /// sessions went quiet, and one that comes back walks again.
    fn purge(&mut self, now: i64) {
        self.by_id.retain(|_, (_, at)| now - *at < SEEN_TTL_SECS);
        self.by_id.shrink_to(2 * self.by_id.len());
        self.walks = self.by_id.values().map(|(w, _)| w.heap()).sum();
    }

    fn bytes(&self) -> usize {
        hash_table::<(u64, (LandedWalk, i64))>(self.by_id.capacity()) + self.walks
    }
}

impl NoticeState {
    /// What of `found` (ranked) to say to `session` now, marked said:
    /// [`pick`](SeenSessions::pick)'s, and for a client that decides a land
    /// on them (`ask.stops`) every one that stops it, said before or not.
    /// One lock for all of it: of two creates of a changeset at the same
    /// moment, the second must find the stop said to the first as said for
    /// it.
    fn say(&self, session: u64, found: Vec<Found>, ask: &NoticeAsk, now: i64) -> Vec<Found> {
        // Before the lock, which every session shares: the files of a
        // request can be many.
        let by_file = |f: &Found| f.stops_on.iter().any(|p| ask.focus.contains(p));
        let whole = |f: &Found| f.stops_on.iter().any(String::is_empty);
        let stops: Vec<(Found, bool)> = found
            .iter()
            .filter(|_| ask.stops)
            .map(|f| (f, by_file(f)))
            .filter(|(f, by_file)| *by_file || whole(f))
            .map(|(f, by_file)| (f.clone(), by_file))
            .collect();
        let mut all = self.seen.lock().unwrap();
        let purged = all.purged;
        let made = all.said_for(session, ask.changeset);
        let again = stops
            .into_iter()
            .filter(|(f, by_file)| *by_file || made.contains(&f.key))
            .map(|(f, _)| f);
        let mut picked = all.pick(session, found, MAX_NOTICES, now);
        all.say_for(session, ask.changeset, &picked);
        let purged = all.purged != purged;
        drop(all);
        if purged {
            self.landed.lock().unwrap().purge(now);
            self.publish();
        }
        for f in again {
            if !picked.iter().any(|p| p.key == f.key && p.level == f.level) {
                picked.push(f);
            }
        }
        picked
    }

    /// What the notices said and the `landed` walks hold now.
    fn remembered(&self) -> usize {
        let seen = self.seen.lock().unwrap().bytes();
        seen + self.landed.lock().unwrap().bytes()
    }

    /// Set `leep_notices_remembered_bytes` from [`NoticeState::remembered`]:
    /// at each purge, so at most every [`PURGE_FULL_EVERY_SECS`], and when a
    /// session ends.
    fn publish(&self) {
        metrics::gauge!("leep_notices_remembered_bytes").set(self.remembered() as f64);
    }

    /// Forget what `session` was said and the walk kept for it, and take
    /// them off the gauge: it ended, and an ended session asks nothing more.
    /// A request of it still running may remember something again after
    /// this; that expires like any other entry, after [`SEEN_TTL_SECS`].
    /// A session revived under the same id afterwards may be said again
    /// what it was said before it ended.
    pub(crate) fn forget(&self, session: u64) {
        self.seen.lock().unwrap().take(session);
        self.landed.lock().unwrap().forget(session);
        self.publish();
    }

    #[cfg(test)]
    fn seen_bytes(&self) -> usize {
        self.seen.lock().unwrap().bytes()
    }

    #[cfg(test)]
    pub(crate) fn holds(&self, session: u64) -> bool {
        self.seen.lock().unwrap().by_id.contains_key(&session)
            || self.landed.lock().unwrap().by_id.contains_key(&session)
    }

    #[cfg(test)]
    pub(crate) fn remembered_for_test(&self) -> usize {
        self.remembered()
    }

    /// Count the notices `session` followed: a declared path a notice was
    /// about is no longer declared (`declared` is the new scope and
    /// claims), or the session ended (`declared` is `None`), within
    /// [`FOLLOW_WINDOW_SECS`] of the notice. Answers how many.
    fn followed(&self, session: u64, declared: Option<&[String]>, now: i64) -> usize {
        let mut all = self.seen.lock().unwrap();
        let Some(seen) = all.by_id.get_mut(&session) else {
            return 0;
        };
        let mut n = 0;
        for s in seen.iter_mut() {
            if s.followed || now - s.at > FOLLOW_WINDOW_SECS {
                continue;
            }
            let gone = match (declared, &s.mine) {
                (None, _) => true,
                (Some(d), Some((path, true))) => !d.iter().any(|p| paths_overlap(p, path)),
                _ => false,
            };
            if gone {
                s.followed = true;
                n += 1;
                metrics::counter!("leep_notices_followed_total", "level" => s.level.as_str())
                    .increment(1);
            }
        }
        n
    }
}

/// Live sessions of `keyed` (sessions with `s`'s task key) as duplicates,
/// at most [`DUPLICATE_BY_KEY`]. The same principal under the same key is
/// `s`'s own earlier session, never flagged.
pub(crate) fn key_duplicates(s: &Session, keyed: &[Session]) -> Vec<Found> {
    let Some(k) = &s.task_key else {
        return Vec::new();
    };
    let now = unix_now();
    keyed
        .iter()
        .filter(|o| {
            o.id != s.id
                && !o.state.is_ended()
                && o.state_at(now) != SessionState::Expired
                && o.task_key.as_ref() == Some(k)
                && !same_agent_and_task(s, o)
        })
        .take(DUPLICATE_BY_KEY)
        .map(|o| {
            let mut n = notice(NoticeLevel::PossibleDuplicate, Some(o));
            n.by = Some("task_key".into());
            n.untrusted.task_key = Some(k.clone());
            Found {
                level: NoticeLevel::PossibleDuplicate,
                key: format!("session:{}", o.id),
                notice: n,
                mine: None,
                landed_by: None,
                landed_paths: Vec::new(),
                stops_on: Vec::new(),
            }
        })
        .collect()
}

/// Who landed a changeset carrying `agent.session` `key`, for telling a
/// duplicate's land: the key and the creator the server recorded (none
/// when it recorded none). `None` when the creator could not be read: the
/// key alone is whatever the writer chose, so such a land is never tagged.
fn landed_by(
    key: &str,
    creator: Result<Option<leep_core::review_request::CreatedBy>>,
) -> Option<(String, Option<String>)> {
    match creator {
        Ok(c) => Some((key.to_string(), c.map(|c| c.principal))),
        Err(e) => {
            tracing::debug!(error = %e, "reading a landed changeset's creator failed");
            None
        }
    }
}

/// Mark each `landed` overlap that a session with `s`'s task key landed
/// (of `keyed`): `by: task_key`, naming that session and the key, so the
/// agent reads it as its duplicate's land of the task. Matched by the
/// changeset's `agent.session` and, when the server recorded one, its
/// creator; never `s`'s own principal (its own restart).
pub(crate) fn tag_duplicate_lands(s: &Session, landed: &mut [Found], keyed: &[Session]) {
    let Some(k) = &s.task_key else {
        return;
    };
    for f in landed.iter_mut() {
        let Some((key, creator)) = &f.landed_by else {
            continue;
        };
        let twin = keyed.iter().find(|o| {
            o.id != s.id
                && &o.agent_session == key
                && o.task_key.as_ref() == Some(k)
                && o.principal != s.principal
                && creator.as_ref().is_none_or(|c| c == &o.principal)
        });
        if let Some(o) = twin {
            f.notice.by = Some("task_key".into());
            f.notice.session = Some(o.id);
            f.notice.principal = Some(o.principal.clone());
            f.notice.untrusted.task_key = Some(k.clone());
        }
    }
}

/// Each other session once, at its highest level (`found` is ranked),
/// taking the paths a lower level of it named when the highest has none.
/// A duplicate that also works on my file at `same_file` or `claimed` is two
/// notices: the duplicate (with the path) and that one, which stops a land
/// of the file; folded into the duplicate, the claim was never said. A `landed`
/// notice is about its changeset, not the session that landed it: each
/// one passes through, and none stands for that session's live work.
pub(crate) fn one_per_session(found: Vec<Found>) -> Vec<Found> {
    let mut at: HashMap<u64, usize> = HashMap::new();
    let mut out: Vec<Found> = Vec::with_capacity(found.len());
    // Per item of `out`: a duplicate whose path notice was kept apart.
    let mut split: Vec<bool> = Vec::with_capacity(found.len());
    for f in found {
        if f.notice.changeset.is_some() {
            out.push(f);
            split.push(false);
            continue;
        }
        let Some(id) = f.notice.session else {
            out.push(f);
            split.push(false);
            continue;
        };
        match at.get(&id) {
            Some(&i) => {
                let kept = &mut out[i];
                let own = kept.level == NoticeLevel::PossibleDuplicate
                    && f.level >= NoticeLevel::SameFile
                    && f.level < NoticeLevel::PossibleDuplicate
                    && !std::mem::replace(&mut split[i], true);
                if kept.notice.untrusted.path.is_none() {
                    kept.notice.untrusted.path = f.notice.untrusted.path.clone();
                    kept.notice.untrusted.other_path = f.notice.untrusted.other_path.clone();
                    kept.mine = kept.mine.take().or_else(|| f.mine.clone());
                }
                if own {
                    out.push(f);
                    split.push(true);
                }
            }
            None => {
                at.insert(id, out.len());
                out.push(f);
                split.push(false);
            }
        }
    }
    out
}

/// One part of the overlaps, within `bound`; nothing (counted) if it
/// fails or runs out of time.
async fn part<T: Default>(bound: Duration, f: impl std::future::Future<Output = Result<T>>) -> T {
    match tokio::time::timeout(bound, f).await {
        Ok(Ok(found)) => found,
        Ok(Err(e)) => {
            metrics::counter!("leep_notices_omitted_total", "reason" => "error").increment(1);
            tracing::debug!(error = %e, "computing notices failed");
            T::default()
        }
        Err(_) => {
            metrics::counter!("leep_notices_omitted_total", "reason" => "timeout").increment(1);
            T::default()
        }
    }
}

pub(crate) fn cut(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn notice(level: NoticeLevel, other: Option<&Session>) -> Notice {
    Notice {
        item: None,
        level: level.as_str().to_string(),
        session: other.map(|o| o.id),
        principal: other.map(|o| o.principal.clone()),
        changeset: None,
        count: None,
        by: None,
        similarity: None,
        via: None,
        landed_on: None,
        stacked: None,
        untrusted: NoticeText {
            title: other.map_or_else(String::new, |o| cut(&o.title, NOTICE_TITLE_BYTES)),
            ..Default::default()
        },
    }
}

/// The files a land's pre-flight check is about: the request's own paths
/// (`focus`, a changeset's changed files), or without a request the
/// session's touched files, claims and scope, at most [`MAX_PROBED_PATHS`].
fn stop_files(s: &Session, focus: &[String]) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    let all: Box<dyn Iterator<Item = &String>> = if focus.is_empty() {
        Box::new(s.touched.iter().chain(&s.claims).chain(&s.scope))
    } else {
        Box::new(focus.iter())
    };
    for p in all {
        if files.len() >= MAX_PROBED_PATHS {
            break;
        }
        if !files.contains(p) {
            files.push(p.clone());
        }
    }
    files
}

/// What `f` stops a land of ([`Found::stops_on`]): `""` alone for a
/// notice that stops whatever the files (a duplicate, a duplicate's land),
/// so it is said as such once; else the files of `files` it stops.
fn stops_on(f: &Found, files: &[String]) -> Vec<String> {
    if f.notice.stops_land::<&str>(&[]) {
        return vec![String::new()];
    }
    files
        .iter()
        .filter(|p| f.notice.stops_land(std::slice::from_ref(*p)))
        .cloned()
        .collect()
}

/// One path probed for overlaps.
#[derive(Clone, Debug)]
struct Probe {
    path: String,
    /// The session declared it (scope or claim).
    declared: bool,
    /// The session claimed it.
    claimed: bool,
    /// Only related to the task (a context pack's co-change or search
    /// file), not the session's or the request's own.
    related: bool,
}

/// The session's paths to probe: `focus` (the request's own paths) first,
/// then claims, scope and touched paths, then `related` paths, each once,
/// at most [`MAX_PROBED_PATHS`].
fn probed(s: &Session, focus: &[String], related: &[String]) -> Vec<Probe> {
    let declared: BTreeSet<&str> = s
        .scope
        .iter()
        .chain(&s.claims)
        .map(String::as_str)
        .collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let own = focus
        .iter()
        .chain(&s.claims)
        .chain(&s.scope)
        .chain(&s.touched)
        .map(|p| (p, false));
    for (p, related) in own.chain(related.iter().map(|p| (p, true))) {
        if out.len() >= MAX_PROBED_PATHS {
            break;
        }
        if seen.insert(p.as_str()) {
            out.push(Probe {
                path: p.clone(),
                declared: declared.contains(p.as_str()),
                claimed: !related && s.claims.contains(p),
                related,
            });
        }
    }
    out
}

/// How a found overlap ranks: on my own paths above one found only through
/// related files, then by level. Higher first.
pub(crate) fn rank(f: &Found) -> (bool, NoticeLevel) {
    (f.notice.via.is_none(), f.level)
}

/// The level of another session's path `theirs` (of `kind`) against mine
/// (`mine_claimed` when I claimed it). Equal paths are `same_file` (or
/// `claimed`). When one path only lies in a directory the other named,
/// the overlap is `in_scope`, below `same_file`: a session that scoped a
/// shared directory (`changelog.d`, `crates/leep-cli/src`) would otherwise
/// meet every session working on any file in it at `same_file`, and real
/// same-file overlaps drown. A claim on the directory keeps its level: their
/// claim holding my path is `claimed`, my claim holding theirs `same_file`
/// (or `claimed` when theirs is a claim too).
pub fn path_level(
    mine: &str,
    mine_claimed: bool,
    theirs: &str,
    kind: PathKind,
) -> Option<NoticeLevel> {
    let claimed = kind == PathKind::Claim;
    if mine == theirs {
        return Some(if claimed {
            NoticeLevel::Claimed
        } else {
            NoticeLevel::SameFile
        });
    }
    if paths_overlap(mine, theirs) {
        // Not equal: one lies in a directory the other named.
        let dir_is_theirs = mine.len() > theirs.len();
        let dir_claimed = if dir_is_theirs { claimed } else { mine_claimed };
        return Some(if !dir_claimed {
            NoticeLevel::InScope
        } else if claimed {
            NoticeLevel::Claimed
        } else {
            NoticeLevel::SameFile
        });
    }
    match (parent_dir(mine), parent_dir(theirs)) {
        (Some(a), Some(b)) if a == b => Some(NoticeLevel::Near),
        _ => None,
    }
}

/// An intent's trigram set: lowercased, every run of other characters one
/// space. Empty when shorter than [`MIN_INTENT_BYTES`].
pub fn intent_trigrams(title: &str, approach: &str) -> Vec<u32> {
    let mut text = String::from(" ");
    for c in title.chars().chain([' ']).chain(approach.chars()) {
        if c.is_alphanumeric() {
            text.extend(c.to_lowercase());
        } else if !text.ends_with(' ') {
            text.push(' ');
        }
    }
    if !text.ends_with(' ') {
        text.push(' ');
    }
    if text.trim().len() < MIN_INTENT_BYTES {
        return Vec::new();
    }
    crate::search::trigram::extract(text.as_bytes())
}

/// What a session says it is doing, as compared for duplicates: its
/// trigrams, the paths it names (words with a `/`, or a name and an
/// extension), its telling words and, once its own paths are known
/// ([`Intent::with_paths`]), the parts of them it names: its subjects.
#[derive(Clone, Debug, Default)]
pub struct Intent {
    grams: Vec<u32>,
    paths: BTreeSet<String>,
    words: BTreeSet<String>,
    /// The words of the title's leading area tag (`server:`,
    /// `fix(api):`): where, not what, so never a subject.
    tag: BTreeSet<String>,
    subjects: BTreeSet<String>,
}

impl Intent {
    /// The intent with the words of a task key added (`BILL-42-reject-reasons`
    /// adds `reject` and `reason`); its trigrams are the title's and
    /// approach's alone, so a key never makes two titles alike by itself.
    pub fn with_key(mut self, key: Option<&str>) -> Self {
        if let Some(k) = key {
            self.words.extend(telling_words(k));
        }
        self
    }

    /// The intent with its subjects: the parts of the session's own paths
    /// (scope, claims, touched) that its words name, so `job` for
    /// "Retry failed jobs" scoped to `src/jobs/mod.rs`. Call after
    /// [`Intent::with_key`].
    pub fn with_paths<'a>(mut self, paths: impl IntoIterator<Item = &'a str>) -> Self {
        let parts: BTreeSet<String> = paths.into_iter().flat_map(path_parts).collect();
        self.subjects = parts
            .into_iter()
            .filter(|p| {
                self.words
                    .iter()
                    .any(|w| !self.tag.contains(w) && names_part(w, p))
            })
            .collect();
        self
    }

    /// Whether this intent has subjects and `other` mentions none of them.
    fn own_subject(&self, other: &Intent) -> bool {
        !self.subjects.is_empty()
            && !self
                .subjects
                .iter()
                .any(|p| other.words.iter().any(|w| names_part(w, p)))
    }
}

/// File names that every directory may have and that say nothing about
/// what is in it.
const ENTRY_NAMES: &[&str] = &["mod", "lib", "main", "index", "init"];

/// The words of a path's directories and file stem, reduced like
/// [`telling_words`]: `src/jobs/mod.rs` gives `job`.
fn path_parts(path: &str) -> Vec<String> {
    let mut parts: Vec<&str> = path.split('/').collect();
    if let Some(last) = parts.last_mut() {
        if let Some((stem, _)) = last.rsplit_once('.') {
            *last = stem;
        }
    }
    parts
        .into_iter()
        .flat_map(|c| c.split(|c: char| !c.is_alphanumeric()))
        .filter_map(telling_word)
        .filter(|w| !ENTRY_NAMES.contains(&w.as_str()))
        .collect()
}

/// Whether word `w` names path part `p`: one starts the other (`exp`,
/// `export`), or they share their first five letters (`notification`,
/// `notify`). Loose on purpose: it only ever matches a session's words
/// against its own paths.
fn names_part(w: &str, p: &str) -> bool {
    let common = w.bytes().zip(p.bytes()).take_while(|(a, b)| a == b).count();
    common >= 5 || common >= 3 && common == w.len().min(p.len())
}

/// A word reduced so plural, past and gerund forms meet: `reasons` and
/// `reason`, `rejected` and `reject`, `detection` and `detect`.
fn stem(w: &str) -> String {
    for suffix in ["ions", "ion", "ings", "ing", "ed", "s"] {
        if let Some(r) = w.strip_suffix(suffix) {
            if r.len() >= 3 && !(suffix == "s" && r.ends_with('s')) {
                return r.to_string();
            }
        }
    }
    w.to_string()
}

/// The words of `text` that tell a task apart: lowercased, split on
/// anything not a letter or digit, stemmed, without [`PLAIN_WORDS`],
/// numbers and words of fewer than three letters. Paths are left out
/// (they are compared on their own); their parts would match too easily.
fn telling_words(text: &str) -> BTreeSet<String> {
    text.split_whitespace()
        .filter(|w| !is_path_word(w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_')))
        .flat_map(|w| w.split(|c: char| !c.is_alphanumeric()))
        .filter_map(telling_word)
        .collect()
}

/// One piece of text (no separators in it) as a telling word, if it is
/// one.
fn telling_word(w: &str) -> Option<String> {
    let w = w.to_lowercase();
    if w.len() < 3 || w.bytes().all(|b| b.is_ascii_digit()) || PLAIN_WORDS.contains(&w.as_str()) {
        return None;
    }
    let w = stem(&w);
    (!PLAIN_WORDS.contains(&w.as_str())).then_some(w)
}

/// The telling words of `title`'s leading area tag, `server:` or
/// `fix(api):`, if it has one.
fn area_tag(title: &str) -> BTreeSet<String> {
    match title.split_whitespace().next() {
        Some(t) if t.len() > 1 && t.ends_with(':') => telling_words(t),
        _ => BTreeSet::new(),
    }
}

/// A word naming a path: one with a `/`, or a name and an extension.
fn is_path_word(w: &str) -> bool {
    w.contains('/')
        || w.split_once('.').is_some_and(|(a, b)| {
            !a.is_empty() && !b.is_empty() && b.chars().all(char::is_alphanumeric)
        })
}

pub fn intent(title: &str, approach: &str) -> Intent {
    let paths = title
        .split_whitespace()
        .chain(approach.split_whitespace())
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_'))
        .filter(|w| is_path_word(w))
        .map(str::to_lowercase)
        .collect();
    let mut words = telling_words(title);
    words.extend(telling_words(approach));
    Intent {
        grams: intent_trigrams(title, approach),
        paths,
        words,
        tag: area_tag(title),
        subjects: BTreeSet::new(),
    }
}

/// How alike two intents are, in percent: trigram similarity, but none
/// when both name paths and share none. A template filled in with other
/// files ("Fix flaky test in <path>") is other work, however long the
/// shared words.
pub fn alike(a: &Intent, b: &Intent) -> u32 {
    if !a.paths.is_empty() && !b.paths.is_empty() && a.paths.is_disjoint(&b.paths) {
        return 0;
    }
    similarity(&a.grams, &b.grams)
}

/// How much two intents say the same task in other words: the telling
/// words they share, as a percent of the smaller intent's, when they share
/// at least [`MIN_SHARED_WORDS`]; else 0. Catches "reject reasons in land
/// answers" and "show why a land was rejected (reasons)", which trigrams
/// miss. Like [`alike`], none when both name paths and share none; and
/// none when each names a subject of its own the other never mentions:
/// "Retry failed jobs with backoff" (in `src/jobs`) and "Retry failed
/// notification sends with backoff" (in `src/notify`) share how, not
/// what.
pub fn shared_words(a: &Intent, b: &Intent) -> u32 {
    if !a.paths.is_empty() && !b.paths.is_empty() && a.paths.is_disjoint(&b.paths) {
        return 0;
    }
    if a.own_subject(b) && b.own_subject(a) {
        return 0;
    }
    let both = a.words.intersection(&b.words).count();
    let fewer = a.words.len().min(b.words.len());
    if both < MIN_SHARED_WORDS || fewer == 0 {
        return 0;
    }
    (both * 100 / fewer) as u32
}

/// The same agent on the same task under another session key (a
/// restart): the same principal and task key. It is not told about
/// itself.
fn same_agent_and_task(s: &Session, o: &Session) -> bool {
    s.task_key.is_some() && o.task_key == s.task_key && o.principal == s.principal
        || same_session(s, o)
}

/// `o` is `s` itself, by key rather than id: a context pack whose lookup of
/// the caller's session gave up stands one in (id 0) under the same
/// principal and key, and must not find the caller as its own overlap.
fn same_session(s: &Session, o: &Session) -> bool {
    !s.agent_session.is_empty() && o.agent_session == s.agent_session && o.principal == s.principal
}

/// Jaccard similarity of two sorted trigram sets, in percent.
pub fn similarity(a: &[u32], b: &[u32]) -> u32 {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let (mut i, mut j, mut both) = (0, 0, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                both += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let either = a.len() + b.len() - both;
    (both * 100 / either) as u32
}

/// The first changed path of `cs` overlapping `p`: `p` itself, a directory
/// above it, or a path below it.
fn changed_near<'a>(cs: &'a Changeset, p: &str) -> Option<&'a str> {
    let at = |q: &str| {
        RepoPath::new(q)
            .ok()
            .and_then(|k| cs.changes.get_key_value(&k).map(|(k, _)| k.as_str()))
    };
    if let Some(hit) = at(p).or_else(|| ancestors(p).into_iter().find_map(at)) {
        return Some(hit);
    }
    let start = RepoPath::new(p).ok()?;
    cs.changes
        .range((Bound::Excluded(start), Bound::Unbounded))
        .map(|(k, _)| k.as_str())
        .take_while(|k| k.starts_with(p))
        .find(|k| k.as_bytes().get(p.len()) == Some(&b'/'))
}

impl Repo {
    /// Answers carry notices (`true`, the default) or not (`--notices
    /// off`); explicit overlap queries answer either way.
    pub fn with_notices(mut self, on: bool) -> Self {
        self.notices_on = on;
        self
    }

    pub fn notices_on(&self) -> bool {
        self.notices_on && self.coord.is_some()
    }

    /// An idle session quiet for `secs` is stale: listed as such and
    /// raising no path notices (`--session-stale-after`); 0 never.
    pub fn with_session_stale_after(mut self, secs: i64) -> Self {
        self.session_stale_after = secs.max(0);
        self
    }

    pub fn session_stale_after(&self) -> i64 {
        self.session_stale_after
    }

    /// Take `name` as the ref work lands on when a session names none
    /// (`--default-ref`, default `main`).
    pub fn with_default_ref(mut self, name: &str) -> Self {
        self.default_ref = Arc::from(name);
        self
    }

    pub fn default_ref(&self) -> &str {
        &self.default_ref
    }

    /// Everything overlapping `s` now, highest level first. Path levels
    /// need `near_paths`; `landed` walks the target ref; duplicates by
    /// task key read one indexed listing, and by wording (when
    /// `duplicates`) recent sessions. The parts run together, each within
    /// `bound`: one that fails or runs out of time is left out (and
    /// counted), never the others.
    pub async fn find_overlaps(
        &self,
        s: &Session,
        focus: &[String],
        duplicates: bool,
        bound: Duration,
    ) -> Vec<Found> {
        let similar = async {
            if duplicates {
                part(bound, self.similar_duplicates(s)).await
            } else {
                Vec::new()
            }
        };
        let (paths, mut landed, keyed, similar) = tokio::join!(
            part(bound, self.path_overlaps(s, focus, &[])),
            part(bound, self.landed_overlaps(s)),
            part(bound, self.key_sessions(s)),
            similar,
        );
        tag_duplicate_lands(s, &mut landed, &keyed);
        let files = stop_files(s, focus);
        for f in &mut landed {
            // Name the file of the request (or the session's) it changed.
            if let Some(p) = f.landed_paths.iter().find(|p| files.contains(p)) {
                f.notice.untrusted.path = Some(p.clone());
                f.notice.untrusted.other_path = Some(p.clone());
            }
        }
        let mut found = paths;
        found.extend(landed);
        // By key before by wording: one session flagged both ways is one
        // notice, `by: task_key`.
        found.extend(key_duplicates(s, &keyed));
        found.extend(similar);
        // Stable: within a level, the order each part found them in.
        found.sort_by_key(|f| std::cmp::Reverse(rank(f)));
        let mut found = one_per_session(found);
        for f in &mut found {
            f.stops_on = stops_on(f, &files);
        }
        found
    }

    /// [`mark_stacked`](Self::mark_stacked) until [`MARK_MARGIN`] before
    /// `deadline`, so a caller's own timeout at `deadline` never drops the
    /// notices for it; past that they go unmarked. Called on the notices
    /// an answer carries, after the cut, so it asks about those only.
    async fn mark_stacked_until(
        &self,
        s: &Session,
        found: &mut [Found],
        deadline: tokio::time::Instant,
    ) {
        let until = deadline.checked_sub(MARK_MARGIN).unwrap_or(deadline);
        let _ = tokio::time::timeout_at(until, self.mark_stacked(s, found)).await;
    }

    /// Mark the notices about another session of `s`'s principal whose
    /// head is in the history of `s`'s head, or the reverse: work stacked
    /// on the same files under one login (ADR 0096, amendment of
    /// 2026-12-28). That is all the server knows: a shared token makes it
    /// another agent. Another principal is never marked, whatever the
    /// ancestry, nor `anonymous`, which is everyone without a token. Each
    /// notice of the principal costs one session read and at most two
    /// ancestry questions.
    async fn mark_stacked(&self, s: &Session, found: &mut [Found]) {
        let (Some(coord), Some(mine)) = (self.coord.as_ref(), s.head) else {
            return;
        };
        if s.principal == crate::sessions::ANONYMOUS {
            return;
        }
        for f in found.iter_mut() {
            if f.notice.principal.as_deref() != Some(s.principal.as_str()) {
                continue;
            }
            let Some(id) = f.notice.session else { continue };
            let Ok(Some(o)) = coord.get_session(id).await else {
                continue;
            };
            let Some(theirs) = o.head.filter(|_| o.principal == s.principal) else {
                continue;
            };
            let below = matches!(self.is_ancestor(theirs, mine).await, Ok(true));
            if below || matches!(self.is_ancestor(mine, theirs).await, Ok(true)) {
                f.notice.stacked = Some(o.target_ref.unwrap_or_default());
            }
        }
    }

    /// Path levels of other live sessions against `s`'s paths, `focus`
    /// (the request's own) first. A session met only on a `related` path
    /// is marked `via: related` and ranks below every one met on mine:
    /// its level says how it meets a file related to the task, never mine.
    pub(crate) async fn path_overlaps(
        &self,
        s: &Session,
        focus: &[String],
        related: &[String],
    ) -> Result<Vec<Found>> {
        let Some(coord) = self.coord.as_ref() else {
            return Ok(Vec::new());
        };
        let mine = probed(s, focus, related);
        if mine.is_empty() {
            return Ok(Vec::new());
        }
        let q = NearQuery {
            paths: mine.iter().map(|p| p.path.clone()).collect(),
            siblings: true,
            exclude: Some(s.id),
            per_range: PER_RANGE,
            limit: NEAR_LIMIT,
        };
        let rows = coord.near_paths(&q).await?;
        let now = unix_now();
        // Each row with my first path it meets and how.
        let mut met: Vec<(&leep_core::coord::NearRow, NoticeLevel, usize)> = Vec::new();
        // Sessions at `in_scope` or above per path of theirs: a crowded
        // path is one notice, whichever and however many of mine it holds,
        // at the highest level below `claimed` its sessions meet me at.
        let mut crowd: BTreeMap<&str, (usize, BTreeSet<u64>, NoticeLevel)> = BTreeMap::new();
        for r in &rows {
            // A stale session is most likely left over: its claims and
            // scope no longer warn anyone.
            if r.session.state_at(now) == SessionState::Expired
                || r.session.is_stale_at(now, self.session_stale_after)
                || same_agent_and_task(s, &r.session)
            {
                continue;
            }
            // My own paths first, whatever a related file's level.
            let best = mine
                .iter()
                .enumerate()
                .filter_map(|(i, p)| {
                    path_level(&p.path, p.claimed, &r.path, r.kind).map(|l| (l, i))
                })
                .max_by_key(|(l, i)| {
                    (
                        !mine[*i].related,
                        *l,
                        mine[*i].path == r.path,
                        std::cmp::Reverse(*i),
                    )
                });
            let Some((level, i)) = best else { continue };
            if level >= NoticeLevel::InScope && !mine[i].related {
                let e = crowd.entry(r.path.as_str()).or_insert((
                    i,
                    BTreeSet::new(),
                    NoticeLevel::InScope,
                ));
                e.1.insert(r.session.id);
                e.2 = e.2.max(level.min(NoticeLevel::SameFile));
            }
            met.push((r, level, i));
        }
        let mut out = Vec::new();
        let mut hot: BTreeSet<&str> = BTreeSet::new();
        for (theirs, (i, ids, level)) in &crowd {
            if ids.len() > HOT_SESSIONS {
                let p = &mine[*i];
                let mut n = notice(*level, None);
                n.count = Some(ids.len() as u64);
                n.untrusted.path = Some(p.path.clone());
                n.untrusted.other_path = Some(theirs.to_string());
                out.push(Found {
                    level: *level,
                    key: format!("hot:{theirs}"),
                    notice: n,
                    mine: Some((p.path.clone(), p.declared)),
                    landed_by: None,
                    landed_paths: Vec::new(),
                    stops_on: Vec::new(),
                });
                hot.insert(theirs);
            }
        }
        // The best (level, my path, their path) per other session, leaving
        // out its rows on crowded paths (their count) unless they claim:
        // a session that also meets me on an uncrowded path is named there.
        // A row on one of my paths beats any on a related file.
        // At one level, a row that stops a land of the request's files
        // (the session's touched files without a request) beats one that
        // does not, then a row naming my path itself beats one naming a
        // directory holding it, then my earlier path (the request's own
        // first): the notice names the file both work on, which is what
        // the pre-flight check reads (`Notice::stops_land`).
        let files = stop_files(s, focus);
        type Rank = (bool, NoticeLevel, bool, bool, std::cmp::Reverse<usize>);
        type Best = (Rank, usize, String);
        let mut best: BTreeMap<u64, (&Session, Best)> = BTreeMap::new();
        for (r, level, i) in met {
            if hot.contains(r.path.as_str()) && level < NoticeLevel::Claimed {
                continue;
            }
            let at = (
                !mine[i].related,
                level,
                !mine[i].related && path_stops_land(level.as_str(), &r.path, &files),
                r.path == mine[i].path,
                std::cmp::Reverse(i),
            );
            let e = best
                .entry(r.session.id)
                .or_insert_with(|| (&r.session, (at, i, r.path.clone())));
            if at > e.1 .0 {
                e.1 = (at, i, r.path.clone());
            }
        }
        for (id, (o, ((_, level, _, _, _), i, theirs))) in best.into_iter().rev() {
            let p = &mine[i];
            let mut n = notice(level, Some(o));
            n.untrusted.path = Some(p.path.clone());
            n.untrusted.other_path = Some(theirs);
            if p.related {
                n.via = Some("related".into());
            }
            out.push(Found {
                level,
                key: format!("session:{id}"),
                notice: n,
                mine: Some((p.path.clone(), p.declared)),
                landed_by: None,
                landed_paths: Vec::new(),
                stops_on: Vec::new(),
            });
        }
        Ok(out)
    }

    /// Changesets on `s`'s target ref since its base that touch its paths.
    /// The base is every parent outside the session of the session's own
    /// changesets from its head (at most [`OWN_WALK`]), and its declared
    /// base; the walk down the ref's first parents stops at one of them, at a
    /// change to its paths that its work already holds, or after
    /// [`LANDED_WINDOW`] changesets. Both walks read ahead in batches
    /// (ADR 0030). Progress is kept per session as it goes, so a walk cut
    /// short by the notice bound resumes on the next answer; it is redone
    /// when the ref or the session's head moves.
    pub(crate) async fn landed_overlaps(&self, s: &Session) -> Result<Vec<Found>> {
        // A session that never said where it lands (inferred from an older
        // client's commit) is taken to land on the default ref.
        let target = s.target_ref.as_deref().unwrap_or(&self.default_ref);
        // Said as "landed on <ref>", never "your target ref": the session
        // did not say this one.
        let landed_on = s.target_ref.is_none().then(|| target.to_string());
        if s.head.is_none() && s.base.is_none() {
            return Ok(Vec::new());
        }
        let Some(tip) = self.meta().get_ref(target).await? else {
            return Ok(Vec::new());
        };
        let kept = self.notices.landed.lock().unwrap().get(s.id);
        let mut w = match kept {
            Some(w) if w.head == s.head && w.tip == tip => w,
            // The same work on a moved ref: its base stands, the walk does not.
            Some(w) if w.head == s.head => LandedWalk::restart(w, tip),
            _ => {
                let Some((bases, own)) = self.landed_bases(s).await? else {
                    return Ok(Vec::new());
                };
                LandedWalk {
                    tip,
                    head: s.head,
                    bases,
                    own,
                    at: Some(tip),
                    walked: 0,
                    found: Vec::new(),
                }
            }
        };
        let mine = probed(s, &[], &[]);
        let mut reader = ChainReader::new();
        while let Some(id) = w.at {
            if w.walked >= LANDED_WINDOW || w.bases.contains(&id) || w.own.contains(&id) {
                w.at = None;
                break;
            }
            let cs = reader.read(self, id, LANDED_WINDOW - w.walked).await?;
            w.walked += 1;
            w.at = cs.parents.first().copied();
            if !self.is_own(s, id, &cs).await? {
                // The paths of mine it changed itself, so the notice can
                // name the file a request changes rather than a directory
                // holding it (see `find_overlaps`).
                let exact = |p: &&Probe| changed_near(&cs, &p.path) == Some(p.path.as_str());
                let changed: Vec<String> = mine
                    .iter()
                    .filter(exact)
                    .take(MAX_PROBED_PATHS)
                    .map(|p| p.path.clone())
                    .collect();
                let hit = mine
                    .iter()
                    .find(exact)
                    .map(|p| (&p.path, p.declared, p.path.clone()))
                    .or_else(|| {
                        mine.iter().find_map(|p| {
                            changed_near(&cs, &p.path).map(|c| (&p.path, p.declared, c.to_string()))
                        })
                    });
                if let Some((p, declared, theirs)) = hit {
                    // My work can hold it without a base on this chain, after
                    // a merge of the ref. Then it holds everything below too.
                    if self.in_session(s, id).await? {
                        w.at = None;
                        break;
                    }
                    // Who landed it, to tell a duplicate's land (read only
                    // for a hit; kept with the walk).
                    let landed_by = match cs.extra.get(EXTRA_AGENT_SESSION) {
                        Some(k) => landed_by(k, self.created_by_through_rebases(id).await),
                        None => None,
                    };
                    let mut n = notice(NoticeLevel::Landed, None);
                    n.changeset = Some(id);
                    n.landed_on = landed_on.clone();
                    n.untrusted.title =
                        cut(&crate::sessions::title_of(&cs.message), NOTICE_TITLE_BYTES);
                    n.untrusted.path = Some(p.clone());
                    n.untrusted.other_path = Some(theirs);
                    w.found.push(Found {
                        level: NoticeLevel::Landed,
                        key: format!("landed:{id}"),
                        notice: n,
                        mine: Some((p.clone(), declared)),
                        landed_by,
                        landed_paths: changed,
                        stops_on: Vec::new(),
                    });
                }
            }
            // Kept as it goes: a walk the bound cuts short resumes here.
            self.keep_landed(s.id, &w);
        }
        self.keep_landed(s.id, &w);
        Ok(w.found)
    }

    /// Whether the session's head or declared base has `id` in its history.
    async fn in_session(&self, s: &Session, id: ChangesetId) -> Result<bool> {
        for mine in s.head.into_iter().chain(s.base) {
            if self.is_ancestor(id, mine).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn keep_landed(&self, session: u64, w: &LandedWalk) {
        self.notices
            .landed
            .lock()
            .unwrap()
            .keep(session, w, unix_now());
    }

    /// Whether `cs` (`id`) is the session's own work: it carries the
    /// session's `agent.session` and its creator is the session's
    /// principal (when the server recorded one), so another principal's
    /// work under the same key is not hidden.
    async fn is_own(&self, s: &Session, id: ChangesetId, cs: &Changeset) -> Result<bool> {
        if cs.extra.get(EXTRA_AGENT_SESSION) != Some(&s.agent_session) {
            return Ok(false);
        }
        Ok(self
            .created_by(id)
            .await?
            .is_none_or(|c| c.principal == s.principal))
    }

    /// What the session's work is based on: its declared base and the
    /// parents outside the session of its own changesets from its head, at
    /// most [`OWN_WALK`]; with those own changesets. A changeset that is
    /// gone (collected) ends the walk there; `None` when nothing is known
    /// to stop the `landed` walk at.
    async fn landed_bases(
        &self,
        s: &Session,
    ) -> Result<Option<(BTreeSet<ChangesetId>, BTreeSet<ChangesetId>)>> {
        let mut bases: BTreeSet<ChangesetId> = s.base.into_iter().collect();
        let mut own: BTreeSet<ChangesetId> = BTreeSet::new();
        let mut reader = ChainReader::new();
        let mut next = s.head;
        let mut first = true;
        while let Some(id) = next.take() {
            if own.len() >= OWN_WALK || !own.insert(id) {
                break;
            }
            let cs = match reader.read(self, id, OWN_WALK).await {
                Ok(cs) => cs,
                Err(Error::NotFound(_)) => {
                    own.remove(&id);
                    break;
                }
                Err(e) => return Err(e),
            };
            if !first && cs.extra.get(EXTRA_AGENT_SESSION) != Some(&s.agent_session) {
                // Not the session's: its base.
                own.remove(&id);
                bases.insert(id);
                break;
            }
            first = false;
            for (i, p) in cs.parents.iter().enumerate() {
                if i == 0 {
                    next = Some(*p);
                } else {
                    bases.insert(*p);
                }
            }
        }
        if let Some(p) = next {
            bases.insert(p);
        }
        Ok((!bases.is_empty()).then_some((bases, own)))
    }

    /// Sessions with `s`'s task key: the live ones (at most
    /// [`KEY_LIVE_SESSIONS`]), then the landed ones (at most
    /// [`KEY_SESSIONS`]), each newest first, from two indexed listings run
    /// together; none without a key.
    /// Live ones are duplicates; landed ones tell a duplicate's land.
    pub(crate) async fn key_sessions(&self, s: &Session) -> Result<Vec<Session>> {
        let (Some(coord), Some(k)) = (self.coord.as_ref(), &s.task_key) else {
            return Ok(Vec::new());
        };
        // Live and landed apart, each bounded: however many sessions of a
        // reused key landed, they never hide a live duplicate.
        let of = |state, limit| SessionFilter {
            task_key: Some(k.clone()),
            states: vec![state],
            limit,
            skip_paths: true,
            ..Default::default()
        };
        let live = of(SessionState::Active, KEY_LIVE_SESSIONS);
        let landed = of(SessionState::Landed, KEY_SESSIONS);
        let (live, landed) = tokio::join!(coord.list_sessions(&live), coord.list_sessions(&landed));
        let mut out = live?;
        out.extend(landed?);
        Ok(out)
    }

    /// Live declared sessions whose title and approach are at least
    /// [`SIMILAR_PERCENT`] alike to `s`'s, among the
    /// [`DUPLICATE_CANDIDATES`] newest.
    pub(crate) async fn similar_duplicates(&self, s: &Session) -> Result<Vec<Found>> {
        let Some(coord) = self.coord.as_ref() else {
            return Ok(Vec::new());
        };
        let now = unix_now();
        let live = |o: &Session| {
            o.id != s.id && o.state_at(now) != SessionState::Expired && !same_agent_and_task(s, o)
        };
        let mut out = Vec::new();
        // Only declared intents are compared: an inferred title is a commit
        // subject, and two commits to one file often read alike.
        let me = intent(&s.title, &s.approach)
            .with_key(s.task_key.as_deref())
            .with_paths(s.paths().map(|(_, p)| p));
        if me.grams.is_empty() || s.origin != SessionOrigin::Declared {
            return Ok(out);
        }
        let recent = coord
            .list_sessions(&SessionFilter {
                states: vec![SessionState::Active],
                origin: Some(SessionOrigin::Declared),
                limit: DUPLICATE_CANDIDATES,
                skip_paths: true,
                ..Default::default()
            })
            .await?;
        // Alike by trigrams (`similar`), else by the telling words shared
        // (`words`): a paraphrase, then the same task in other words.
        let mut similar: Vec<(u32, &'static str, &Session)> = Vec::new();
        for o in recent.iter().filter(|o| live(o)) {
            let other = intent(&o.title, &o.approach).with_key(o.task_key.as_deref());
            let pct = alike(&me, &other);
            if pct >= SIMILAR_PERCENT {
                similar.push((pct, "similar", o));
                continue;
            }
            if shared_words(&me, &other) < SHARED_WORDS_PERCENT {
                continue;
            }
            // A pair by words is rare: only then are the other's paths
            // read (the listing skips them), to tell apart two tasks that
            // share how but each name their own part of the tree.
            let other = if me.subjects.is_empty() {
                other
            } else {
                match coord.get_session(o.id).await? {
                    Some(full) => other.with_paths(full.paths().map(|(_, p)| p)),
                    None => continue,
                }
            };
            let pct = shared_words(&me, &other);
            if pct >= SHARED_WORDS_PERCENT {
                similar.push((pct, "words", o));
            }
        }
        similar.sort_by_key(|s| std::cmp::Reverse(s.0));
        for (pct, by, o) in similar {
            let mut n = notice(NoticeLevel::PossibleDuplicate, Some(o));
            n.by = Some(by.into());
            n.similarity = Some(pct);
            out.push(Found {
                level: NoticeLevel::PossibleDuplicate,
                key: format!("session:{}", o.id),
                notice: n,
                mine: None,
                landed_by: None,
                landed_paths: Vec::new(),
                stops_on: Vec::new(),
            });
        }
        Ok(out)
    }

    /// `GET /v1/sessions/{id}/overlaps`: everything overlapping session
    /// `id` now, every level and duplicates, highest first, none held back.
    pub async fn session_overlaps(&self, id: u64) -> Result<OverlapsResponse> {
        let coord = self
            .coord
            .as_ref()
            .ok_or_else(|| Error::NotFound("sessions: this server keeps none".into()))?;
        let started = tokio::time::Instant::now();
        let s = tokio::time::timeout(OVERLAPS_BOUND, coord.get_session(id))
            .await
            .map_err(|_| Error::Other("sessions: the coordination store did not answer".into()))??
            .ok_or_else(|| Error::NotFound(format!("session {id}")))?;
        let overlaps = if s.state.is_ended() {
            Vec::new()
        } else {
            let mut found: Vec<Found> = self
                .find_overlaps(&s, &[], true, OVERLAPS_BOUND)
                .await
                .into_iter()
                .take(MAX_OVERLAPS)
                .collect();
            self.mark_stacked_until(&s, &mut found, started + OVERLAPS_BOUND)
                .await;
            found.into_iter().map(|f| f.notice).collect()
        };
        Ok(OverlapsResponse {
            session: id,
            overlaps,
        })
    }

    /// The notices an answer carries for session `s`: at least `ask.min`,
    /// not said to it lately, at most [`MAX_NOTICES`], highest first.
    /// Never fails and never waits past [`NOTICE_BOUND`]: an error or a
    /// slow store leaves the notices out, counted in
    /// `leep_notices_omitted_total`.
    pub async fn notices_for_session(&self, s: &Session, ask: &NoticeAsk) -> Vec<Notice> {
        let deadline = tokio::time::Instant::now() + NOTICE_BOUND;
        self.notices_for_session_until(s, ask, deadline).await
    }

    /// [`Repo::notices_for_session`], its stacked marks ending before
    /// `deadline`, the caller's.
    async fn notices_for_session_until(
        &self,
        s: &Session,
        ask: &NoticeAsk,
        deadline: tokio::time::Instant,
    ) -> Vec<Notice> {
        if !self.notices_on() || s.state.is_ended() {
            return Vec::new();
        }
        let found = self
            .find_overlaps(s, &ask.focus, ask.duplicates, NOTICE_BOUND)
            .await;
        let found: Vec<Found> = found.into_iter().filter(|f| f.level >= ask.min).collect();
        let mut picked = self.notices.say(s.id, found, ask, unix_now());
        self.mark_stacked_until(s, &mut picked, deadline).await;
        picked
            .into_iter()
            .map(|f| {
                metrics::counter!("leep_overlap_notices_total", "level" => f.level.as_str())
                    .increment(1);
                if f.level == NoticeLevel::PossibleDuplicate {
                    let by = match f.notice.by.as_deref() {
                        Some("task_key") => "task_key",
                        Some("words") => "words",
                        _ => "similar",
                    };
                    metrics::counter!("leep_duplicate_sessions_flagged_total", "by" => by)
                        .increment(1);
                }
                f.notice
            })
            .collect()
    }

    /// [`Repo::notices_for_session`] for `principal`'s live session of
    /// `key`, looked up within the same bound; nothing when there is none.
    pub async fn notices_for(&self, principal: &str, key: &str, ask: &NoticeAsk) -> Vec<Notice> {
        if !self.notices_on() {
            return Vec::new();
        }
        let Some(coord) = self.coord.as_ref() else {
            return Vec::new();
        };
        let filter = SessionFilter {
            principal: Some(principal.to_string()),
            agent_session: Some(key.to_string()),
            states: vec![SessionState::Active],
            limit: 1,
            ..Default::default()
        };
        let started = tokio::time::Instant::now();
        let s = match tokio::time::timeout(NOTICE_BOUND, coord.list_sessions(&filter)).await {
            Ok(Ok(mut v)) => match v.pop() {
                Some(s) => s,
                None => return Vec::new(),
            },
            Ok(Err(_)) => {
                metrics::counter!("leep_notices_omitted_total", "reason" => "error").increment(1);
                return Vec::new();
            }
            Err(_) => {
                metrics::counter!("leep_notices_omitted_total", "reason" => "timeout").increment(1);
                return Vec::new();
            }
        };
        let deadline = started + NOTICE_BOUND;
        match tokio::time::timeout_at(deadline, self.notices_for_session_until(&s, ask, deadline))
            .await
        {
            Ok(n) => n,
            Err(_) => {
                metrics::counter!("leep_notices_omitted_total", "reason" => "timeout").increment(1);
                Vec::new()
            }
        }
    }

    /// A session changed its declared paths (`Some`) or ended (`None`):
    /// count the recent notices it followed (`leep_notices_followed_total`).
    pub fn note_scope_change(&self, session: u64, declared: Option<&[String]>) -> usize {
        self.notices.followed(session, declared, unix_now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_by_path() {
        use NoticeLevel::*;
        let l = |a, b, k| path_level(a, false, b, k);
        assert_eq!(l("src/a.rs", "src/a.rs", PathKind::Touched), Some(SameFile));
        assert_eq!(l("src", "src", PathKind::Scope), Some(SameFile));
        assert_eq!(l("src/a.rs", "src/a.rs", PathKind::Claim), Some(Claimed));
        // A directory only scoped (or touched, folded) meets a path in it
        // below `same_file`, whichever side named it.
        assert_eq!(l("src/a.rs", "src", PathKind::Scope), Some(InScope));
        assert_eq!(l("src/a.rs", "src", PathKind::Touched), Some(InScope));
        assert_eq!(l("src", "src/x/y.rs", PathKind::Touched), Some(InScope));
        assert_eq!(l("src", "src/x/y.rs", PathKind::Claim), Some(InScope));
        // A claimed directory keeps the louder level.
        assert_eq!(l("src/a.rs", "src", PathKind::Claim), Some(Claimed));
        let c = |a, b, k| path_level(a, true, b, k);
        assert_eq!(c("src", "src/x/y.rs", PathKind::Touched), Some(SameFile));
        assert_eq!(c("src", "src/x/y.rs", PathKind::Scope), Some(SameFile));
        assert_eq!(c("src", "src/x/y.rs", PathKind::Claim), Some(Claimed));
        assert_eq!(c("src/a.rs", "src", PathKind::Scope), Some(InScope));
        assert_eq!(l("src/a.rs", "src/b.rs", PathKind::Touched), Some(Near));
        assert_eq!(l("src/a.rs", "src/b.rs", PathKind::Claim), Some(Near));
        assert_eq!(l("src/a.rs", "src/x/b.rs", PathKind::Touched), None);
        assert_eq!(l("a.rs", "b.rs", PathKind::Touched), None, "top level");
        assert_eq!(l("src/a", "src/ab", PathKind::Touched), Some(Near));
        assert!(Landed > PossibleDuplicate && PossibleDuplicate > Claimed);
        assert!(Claimed > SameFile && SameFile > InScope && InScope > Near);
    }

    #[test]
    fn the_header_picks_the_minimum() {
        assert_eq!(ask_from_header(None).unwrap().min, NoticeLevel::SameFile);
        assert!(ask_from_header(Some("off")).is_none());
        assert_eq!(
            ask_from_header(Some("near")).unwrap().min,
            NoticeLevel::Near
        );
        assert_eq!(
            ask_from_header(Some("bogus")).unwrap().min,
            NoticeLevel::SameFile
        );
    }

    impl NoticeState {
        fn pick(&self, session: u64, found: Vec<Found>, max: usize, now: i64) -> Vec<Found> {
            let mut all = self.seen.lock().unwrap();
            all.pick(session, found, max, now)
        }
    }

    fn found(level: NoticeLevel, key: &str) -> Found {
        Found {
            level,
            key: key.into(),
            notice: notice(level, None),
            mine: Some(("src/a.rs".into(), true)),
            landed_by: None,
            landed_paths: Vec::new(),
            stops_on: Vec::new(),
        }
    }

    #[test]
    fn notices_are_said_once_and_capped() {
        let st = NoticeState::default();
        let all = || {
            vec![
                found(NoticeLevel::Landed, "l"),
                found(NoticeLevel::Claimed, "c"),
                found(NoticeLevel::SameFile, "s1"),
                found(NoticeLevel::SameFile, "s2"),
            ]
        };
        let keys = |v: Vec<Found>| v.into_iter().map(|f| f.key).collect::<Vec<_>>();
        assert_eq!(keys(st.pick(1, all(), 3, 1000)), ["l", "c", "s1"]);
        assert_eq!(keys(st.pick(1, all(), 3, 1001)), ["s2"], "the rest, once");
        assert!(st.pick(1, all(), 3, 1002).is_empty());
        assert_eq!(keys(st.pick(2, all(), 3, 1002)).len(), 3, "per session");
        // Said again once the memory expires.
        assert_eq!(keys(st.pick(1, all(), 3, 1001 + SEEN_TTL_SECS)).len(), 3);
    }

    /// `leep_notices_remembered_bytes` counts what is remembered: the
    /// table, each session's list and what each entry owns, and nothing
    /// once everything expired.
    #[test]
    fn what_is_remembered_is_counted() {
        let st = NoticeState::default();
        let ask = NoticeAsk::default();
        let say = |session: u64, now: i64| {
            st.say(session, vec![found(NoticeLevel::SameFile, "k")], &ask, now)
        };
        for session in 1..=100 {
            assert_eq!(say(session, 1000).len(), 1);
        }
        // A purge, which shrinks the table; nothing has expired.
        say(200, 1000 + PURGE_EVERY_SECS);
        // A session's list starts with room for 4.
        let entry = heap_of::<Seen>(4) + heap(1) + heap("src/a.rs".len());
        let b = st.seen_bytes();
        assert!(
            b >= 101 * entry + hash_table::<(u64, Vec<Seen>)>(101),
            "{b}"
        );
        let most = 101 * entry + hash_table::<(u64, Vec<Seen>)>(202);
        assert!(b <= most, "{b} {most}");
        assert_eq!(st.remembered(), b, "no landed walks");
        st.say(
            300,
            Vec::new(),
            &ask,
            1000 + PURGE_EVERY_SECS + SEEN_TTL_SECS + 1,
        );
        assert_eq!(st.seen_bytes(), 0, "all expired");
    }

    fn walk() -> LandedWalk {
        let id = ChangesetId(leep_core::Hash::of_blob(b"tip"));
        LandedWalk {
            tip: id,
            head: Some(id),
            bases: BTreeSet::from([id]),
            own: BTreeSet::new(),
            at: None,
            walked: 3,
            found: vec![found(NoticeLevel::SameFile, "l")],
        }
    }

    /// A session's end takes what it was said and its `landed` walk off
    /// the memory, and the gauge back to what it was before the session.
    #[test]
    fn an_ended_session_is_forgotten() {
        let st = NoticeState::default();
        let ask = NoticeAsk::default();
        let say = |session: u64, now: i64| {
            st.say(session, vec![found(NoticeLevel::SameFile, "k")], &ask, now)
        };
        say(1, 1000);
        say(2, 1000);
        st.landed.lock().unwrap().keep(1, &walk(), 1000);
        let before = st.remembered();
        let rooms = || {
            (
                st.seen.lock().unwrap().by_id.capacity(),
                st.landed.lock().unwrap().by_id.capacity(),
            )
        };
        let room = rooms();
        say(3, 1001);
        st.landed.lock().unwrap().keep(3, &walk(), 1001);
        st.landed.lock().unwrap().keep(3, &walk(), 1002);
        assert!(st.holds(3));
        assert!(st.remembered() > before);
        // The tables had room for the third session, so nothing else moved.
        assert_eq!(rooms(), room);
        st.forget(3);
        assert!(!st.holds(3));
        assert_eq!(st.remembered(), before);
        st.forget(99);
        assert_eq!(st.remembered(), before, "a session never said anything");
        // The others are untouched.
        assert!(st.holds(1) && st.holds(2));
        assert!(say(2, 1003).is_empty(), "2 is still not said twice");
    }

    /// A request that runs through its session's end may remember again
    /// what it said and keep its walk; both expire as any entry does, and
    /// the gauge goes with them.
    #[test]
    fn what_a_request_keeps_after_its_sessions_end_expires() {
        let st = NoticeState::default();
        let ask = NoticeAsk::default();
        let say = |session: u64, now: i64| {
            st.say(session, vec![found(NoticeLevel::SameFile, "k")], &ask, now)
        };
        say(1, 1000);
        st.forget(1);
        // Only the table's room is left, until a purge shrinks it.
        let room = st.seen.lock().unwrap().by_id.capacity();
        assert_eq!(st.remembered(), hash_table::<(u64, Vec<Seen>)>(room));
        // The answer still being made for it.
        assert_eq!(say(1, 1001).len(), 1);
        st.landed.lock().unwrap().keep(1, &walk(), 1001);
        assert!(st.holds(1));
        // Nothing asks for it again; a purge after the expiry drops both.
        st.say(2, Vec::new(), &ask, 1000 + SEEN_TTL_SECS);
        assert!(st.holds(1), "not expired yet");
        st.say(2, Vec::new(), &ask, 1001 + SEEN_TTL_SECS + PURGE_EVERY_SECS);
        assert!(!st.holds(1));
        assert_eq!(st.remembered(), 0);
    }

    /// A walk asked for again is kept; one not asked for within
    /// [`SEEN_TTL_SECS`] goes at the next purge.
    #[test]
    fn landed_walks_of_quiet_sessions_go() {
        let st = NoticeState::default();
        let ask = NoticeAsk::default();
        st.say(9, Vec::new(), &ask, 1000);
        st.landed.lock().unwrap().keep(1, &walk(), 1000);
        st.landed.lock().unwrap().keep(2, &walk(), 1000);
        st.landed
            .lock()
            .unwrap()
            .keep(2, &walk(), 1000 + SEEN_TTL_SECS);
        st.say(9, Vec::new(), &ask, 1000 + SEEN_TTL_SECS + 1);
        assert!(!st.holds(1));
        assert!(st.holds(2));
        let one = st.remembered();
        assert_eq!(one, st.landed.lock().unwrap().bytes());
        assert!(one >= walk().heap(), "{one}");
    }

    /// More overlaps than a session's memory holds: each is said once,
    /// never again while unexpired, however many answers follow.
    #[test]
    fn a_full_memory_never_repeats_a_notice() {
        let st = NoticeState::default();
        let all = || {
            (0..70)
                .map(|i| found(NoticeLevel::SameFile, &format!("s{i}")))
                .collect::<Vec<_>>()
        };
        let mut said = std::collections::BTreeMap::new();
        for t in 0..60 {
            for f in st.pick(1, all(), 3, 1000 + t) {
                *said.entry(f.key).or_insert(0) += 1;
            }
        }
        assert!(said.values().all(|n| *n == 1), "{said:?}");
        assert!(said.contains_key("s0") && said.len() <= MAX_SEEN_PER_SESSION);
    }

    /// A session said at one level is not said again at that level or
    /// below, through any answer; it is when it comes back higher.
    #[test]
    fn a_session_is_said_again_only_higher() {
        let st = NoticeState::default();
        let keys = |v: Vec<Found>| v.into_iter().map(|f| f.level).collect::<Vec<_>>();
        assert_eq!(
            keys(st.pick(
                1,
                vec![found(NoticeLevel::PossibleDuplicate, "session:9")],
                3,
                1000
            ))
            .len(),
            1
        );
        assert!(st
            .pick(1, vec![found(NoticeLevel::SameFile, "session:9")], 3, 1001)
            .is_empty());
        let st = NoticeState::default();
        st.pick(1, vec![found(NoticeLevel::Near, "session:9")], 3, 1000);
        assert_eq!(
            keys(st.pick(1, vec![found(NoticeLevel::Claimed, "session:9")], 3, 1001)),
            [NoticeLevel::Claimed]
        );
        assert!(st
            .pick(1, vec![found(NoticeLevel::Claimed, "session:9")], 3, 1002)
            .is_empty());
    }

    /// Answers that say nothing leave nothing behind, so sessions without
    /// overlaps never fill the memory.
    #[test]
    fn saying_nothing_keeps_nothing() {
        let st = NoticeState::default();
        for id in 0..100 {
            assert!(st.pick(id, Vec::new(), 3, 1000).is_empty());
        }
        st.pick(7, vec![found(NoticeLevel::SameFile, "s")], 3, 1000);
        assert!(st
            .pick(7, vec![found(NoticeLevel::SameFile, "s")], 3, 1001)
            .is_empty());
        assert_eq!(st.seen.lock().unwrap().by_id.len(), 1);
        // Once its notices expire, the session's entry goes too.
        st.pick(7, Vec::new(), 3, 1000 + SEEN_TTL_SECS);
        assert!(st.seen.lock().unwrap().by_id.is_empty());
    }

    /// Creates of one changeset at the same moment, as of a request sent
    /// twice, all hear the duplicate that stops it.
    #[test]
    fn creates_of_one_changeset_at_once_all_hear_its_stop() {
        let st = NoticeState::default();
        let ask = NoticeAsk {
            stops: true,
            changeset: Some(ChangesetId(leep_core::Hash::of_blob(b"c"))),
            ..Default::default()
        };
        let duplicate = Found {
            stops_on: vec![String::new()],
            ..found(NoticeLevel::PossibleDuplicate, "session:9")
        };
        let at_once = std::sync::Barrier::new(4);
        let missed: usize = std::thread::scope(|t| {
            let run = || {
                (0..5000)
                    .filter(|&session| {
                        at_once.wait();
                        st.say(session, vec![duplicate.clone()], &ask, 1000)
                            .is_empty()
                    })
                    .count()
            };
            let all: Vec<_> = (0..4).map(|_| t.spawn(run)).collect();
            all.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(missed, 0, "of 20,000");
    }

    /// Sessions that heard a notice and went away are forgotten once it
    /// expires, long before the memory is full, and nothing said within
    /// [`SEEN_TTL_SECS`] is said again.
    #[test]
    fn expired_sessions_are_forgotten_before_the_memory_is_full() {
        let st = NoticeState::default();
        let say = |id, now| st.pick(id, vec![found(NoticeLevel::SameFile, "s")], 3, now);
        // Two sessions a second, each heard once: 3,600 are unexpired.
        let live = 2 * SEEN_TTL_SECS as u64;
        let mut most = 0;
        for id in 0..10 * live {
            let now = 1000 + id as i64 / 2;
            assert_eq!(say(id, now).len(), 1, "{id}");
            if id >= 1000 {
                assert!(say(id - 1000, now).is_empty(), "{id}: said again");
            }
            most = most.max(st.seen.lock().unwrap().by_id.len());
        }
        assert!(most as u64 > live, "{most}");
        let between = 2 * PURGE_EVERY_SECS as u64;
        assert!(most as u64 <= live + between + 2, "{most} sessions held");
        // Once the sessions stop, one answer to anybody frees the rest.
        let end = 1000 + 5 * live as i64 + SEEN_TTL_SECS;
        st.pick(1, Vec::new(), 3, end);
        let all = st.seen.lock().unwrap();
        assert_eq!((all.by_id.len(), all.by_id.capacity()), (0, 0));
    }

    #[test]
    fn a_narrowed_scope_follows_a_notice() {
        let st = NoticeState::default();
        st.pick(1, vec![found(NoticeLevel::SameFile, "s")], 3, 1000);
        assert_eq!(
            st.followed(1, Some(&["src".into()]), 1100),
            0,
            "still there"
        );
        assert_eq!(st.followed(1, Some(&["docs".into()]), 1100), 1);
        assert_eq!(st.followed(1, None, 1100), 0, "counted once");
        st.pick(1, vec![found(NoticeLevel::Claimed, "c")], 3, 2000);
        assert_eq!(
            st.followed(1, None, 2000 + FOLLOW_WINDOW_SECS + 1),
            0,
            "too late"
        );
        st.pick(1, vec![found(NoticeLevel::Near, "n")], 3, 5000);
        assert_eq!(st.followed(1, None, 5001), 1, "ending follows");
    }

    #[test]
    fn similar_intents_and_near_misses() {
        let sim = |a: &str, b: &str| alike(&intent(a, ""), &intent(b, ""));
        let same = sim(
            "Fix the flaky login test in the auth module",
            "fix flaky login test in auth module",
        );
        assert!(same >= SIMILAR_PERCENT, "{same}");
        let reworded = sim(
            "Retry transient blob store errors on upload",
            "Retry transient blob-store errors during upload",
        );
        assert!(reworded >= SIMILAR_PERCENT, "{reworded}");
        let miss = sim(
            "Fix the flaky login test in the auth module",
            "Fix the flaky logout test in the billing module",
        );
        assert!(miss < SIMILAR_PERCENT, "{miss}");
        let other = sim("Add a cache for blame results", "Fix the flaky login test");
        assert!(other < 20, "{other}");
        assert_eq!(sim("fix bug", "fix bug"), 0, "too short to compare");
        // A shared path or template is not a shared task.
        for (a, b) in [
            (
                "Fix flaky test in crates/leep-server/tests/notices.rs",
                "Fix flaky test in crates/leep-server/tests/sessions.rs",
            ),
            (
                "Fix flaky test in crates/leep-server/tests/land_forwarding.rs",
                "Fix flaky test in crates/leep-server/tests/land_retries.rs",
            ),
            (
                "Bump the version of crates/leep-meta/Cargo.toml",
                "Bump the version of crates/leep-store/Cargo.toml",
            ),
        ] {
            let p = sim(a, b);
            assert!(p < SIMILAR_PERCENT, "{p}: {a:?} {b:?}");
        }
        // The same path and goal still are.
        let p = sim(
            "Fix the flaky test in crates/leep-server/tests/notices.rs",
            "fix flaky test crates/leep-server/tests/notices.rs",
        );
        assert!(p >= SIMILAR_PERCENT, "{p}");
    }

    #[test]
    fn the_same_task_in_other_words() {
        let words = |a: &str, b: &str| shared_words(&intent(a, ""), &intent(b, ""));
        // Last wave's pair: one fix, two wordings, trigrams far apart.
        let (a, b) = (
            "server: return reject reasons in the land response",
            "cli: show why a land was rejected, with the reasons",
        );
        assert!(alike(&intent(a, ""), &intent(b, "")) < SIMILAR_PERCENT);
        assert!(words(a, b) >= SHARED_WORDS_PERCENT, "{}", words(a, b));
        // Stems meet: detection/detect, sessions/session.
        let p = words(
            "detect duplicate sessions by wording",
            "duplicate session detection from the wording of titles",
        );
        assert!(p >= SHARED_WORDS_PERCENT, "{p}");
        // Plain and area words alone never make a pair.
        for (a, b) in [
            (
                "Fix the flaky login test in the auth module",
                "Fix the flaky logout test in the billing module",
            ),
            (
                "cli: fix the test for the server error code",
                "server: fix the cli error code test",
            ),
            (
                "docs: duplicate ADR number check and CI recipe",
                "coord: warn on duplicate work by wording at session start",
            ),
            (
                "who: session-start hint, hide own stale sessions, quiet peers",
                "coord: warn on duplicate work by wording at session start",
            ),
            ("Add a cache for blame results", "Fix the flaky login test"),
        ] {
            assert_eq!(words(a, b), 0, "{a:?} {b:?}");
        }
        // Different paths named: other work, whatever the words.
        assert_eq!(
            words(
                "retry transient upload errors in crates/leep-store/src/s3.rs",
                "retry transient upload errors in crates/leep-store/src/gcs.rs",
            ),
            0
        );
        // A task key's words count; paths inside text do not.
        let me = intent("print why lands are refused", "").with_key(Some("BILL-7-reject-reasons"));
        let other = intent("land: keep reject reasons for the refused land", "");
        assert!(shared_words(&me, &other) >= SHARED_WORDS_PERCENT);
        assert!(
            telling_words("fix the test in crates/leep-cli/src/commands/session.rs").is_empty()
        );
    }

    /// The coordination demo's fourteen unrelated agents, each with a task,
    /// a key and a directory of its own, as `work start` declares them: no
    /// two pair by words. Before subjects, pia's "Retry failed jobs with
    /// backoff" paired lu's "Retry failed notification sends with backoff"
    /// (`retry`, `fail`, `backoff`: 75% of pia's words).
    #[test]
    fn unrelated_tasks_in_one_codebase_do_not_pair() {
        let demo = [
            (
                "Rank exact matches first in search",
                "SRCH-3",
                "src/search/mod.rs",
            ),
            (
                "Batch small writes in the storage layer",
                "STO-8",
                "src/storage/mod.rs",
            ),
            (
                "Show a spinner while the page loads",
                "UI-21",
                "src/ui/mod.rs",
            ),
            (
                "Add a --quiet flag to the command line",
                "CLI-4",
                "src/cli/mod.rs",
            ),
            (
                "Export request latency histograms",
                "MET-2",
                "src/metrics/mod.rs",
            ),
            (
                "Retry failed notification sends with backoff",
                "NOT-6",
                "src/notify/mod.rs",
            ),
            (
                "Stream CSV exports instead of buffering",
                "EXP-1",
                "src/export/mod.rs",
            ),
            ("Add German translations", "I18N-9", "src/i18n/mod.rs"),
            (
                "Evict cache entries by size, not count",
                "CAC-5",
                "src/cache/mod.rs",
            ),
            ("Retry failed jobs with backoff", "JOB-7", "src/jobs/mod.rs"),
            ("Paginate the admin user list", "ADM-3", "src/admin/mod.rs"),
            (
                "Version the public routes under /v2",
                "API-10",
                "src/api/routes.rs",
            ),
            (
                "Return 422 for invalid JSON bodies",
                "API-11",
                "src/api/handlers.rs",
            ),
            ("Document how refunds are taxed", "DOC-2", "docs/billing.md"),
        ];
        let of = |(t, k, p): (&str, &str, &str)| intent(t, "").with_key(Some(k)).with_paths([p]);
        for (i, a) in demo.iter().enumerate() {
            for b in &demo[i + 1..] {
                let w = shared_words(&of(*a), &of(*b));
                assert!(w < SHARED_WORDS_PERCENT, "{a:?} {b:?}: {w}%");
            }
        }
        // It is their own directories that tell them apart: without paths
        // the pair still reads as one task.
        let (lu, pia) = (demo[5], demo[9]);
        let bare = |(t, k, _): (&str, &str, &str)| intent(t, "").with_key(Some(k));
        assert!(shared_words(&bare(lu), &bare(pia)) >= SHARED_WORDS_PERCENT);
        assert_eq!(of(pia).subjects, BTreeSet::from(["job".to_string()]));
        assert_eq!(of(lu).subjects, BTreeSet::from(["notify".to_string()]));

        // More near misses: the same how, each on its own part of the tree.
        for (a, b) in [
            (
                (
                    "Retry failed webhook deliveries with backoff",
                    "src/webhooks/send.rs",
                ),
                (
                    "Retry failed mail deliveries with backoff",
                    "src/mail/smtp.rs",
                ),
            ),
            (
                (
                    "Cache parsed invoices to cut request latency",
                    "src/billing/invoice.rs",
                ),
                (
                    "Cache parsed sessions to cut request latency",
                    "src/auth/session.rs",
                ),
            ),
        ] {
            let (x, y) = (
                intent(a.0, "").with_paths([a.1]),
                intent(b.0, "").with_paths([b.1]),
            );
            assert_eq!(shared_words(&x, &y), 0, "{a:?} {b:?}");
        }
        // A subject is a word naming a part of the session's own paths:
        // "email" names nothing in `src/mail`, so this pair still reads as
        // one task. Advisory, and the cost is one line.
        let x = intent("Retry failed webhook deliveries with backoff", "")
            .with_paths(["src/webhooks/send.rs"]);
        let y = intent("Retry failed email deliveries with backoff", "")
            .with_paths(["src/mail/smtp.rs"]);
        assert!(shared_words(&x, &y) >= SHARED_WORDS_PERCENT);
    }

    /// Subjects never split what is one task: in one directory, across
    /// areas whose tags differ, when one side names no part of its paths,
    /// or when one mentions the other's part.
    #[test]
    fn subjects_keep_the_same_task_paired() {
        let words = |a: (&str, &[&str]), b: (&str, &[&str])| {
            let x = intent(a.0, "").with_paths(a.1.iter().copied());
            let y = intent(b.0, "").with_paths(b.1.iter().copied());
            shared_words(&x, &y)
        };
        for (a, b) in [
            // One directory, other words.
            (
                ("Retry failed jobs with backoff", &["src/jobs/mod.rs"][..]),
                (
                    "Back off and retry when a job failed",
                    &["src/jobs/runner.rs"][..],
                ),
            ),
            // Two halves of one fix: the area tags are where, not what.
            (
                (
                    "api: return reject reasons for refused lands",
                    &["api/land.go"][..],
                ),
                (
                    "web: show the reject reasons of a refused land",
                    &["web/forms.ts"][..],
                ),
            ),
            // Leep's own pair, scoped to the files each changed.
            (
                (
                    "server: return reject reasons in the land response",
                    &["crates/leep-server/src/land.rs"][..],
                ),
                (
                    "cli: show why a land was rejected, with the reasons",
                    &["crates/leep-cli/src/commands/land.rs"][..],
                ),
            ),
            // One names the other's part: the same work seen from two ends.
            (
                (
                    "Retry failed notification jobs with backoff",
                    &["src/notify/mod.rs"][..],
                ),
                ("Retry failed jobs with backoff", &["src/jobs/mod.rs"][..]),
            ),
        ] {
            let w = words(a, b);
            assert!(w >= SHARED_WORDS_PERCENT, "{a:?} {b:?}: {w}%");
        }
    }

    #[test]
    fn path_parts_name_directories_and_file_stems() {
        assert_eq!(path_parts("src/jobs/mod.rs"), ["job"]);
        assert_eq!(
            path_parts("crates/leep-cli/src/commands/land.rs"),
            ["command", "land"]
        );
        assert!(names_part("notificat", "notify"));
        assert!(names_part("exp", "export"));
        assert!(!names_part("job", "jog"));
        assert_eq!(area_tag("fix(api): x"), BTreeSet::from(["api".to_string()]));
        assert!(area_tag("Retry failed jobs").is_empty());
    }

    /// A creator that could not be read never lets the writer-chosen
    /// `agent.session` alone tag a land as a duplicate's.
    #[test]
    fn an_unread_creator_never_tags_a_land() {
        let c = leep_core::review_request::CreatedBy {
            principal: "dee".into(),
            timestamp: 1,
        };
        assert_eq!(
            landed_by("d-1", Ok(Some(c))),
            Some(("d-1".into(), Some("dee".into())))
        );
        assert_eq!(landed_by("d-1", Ok(None)), Some(("d-1".into(), None)));
        assert_eq!(landed_by("d-1", Err(Error::Storage("down".into()))), None);
    }

    #[test]
    fn landed_paths_match_by_component() {
        let content = leep_core::Hash::of_blob(b"x");
        let cs = Changeset {
            parents: vec![],
            author: "a".into(),
            timestamp: 1,
            message: "m".into(),
            changes: ["src/auth/token.rs", "src/authx/a.rs", "src-b/c.rs"]
                .into_iter()
                .map(|p| {
                    (
                        RepoPath::new(p).unwrap(),
                        leep_core::FileChange::Modify {
                            content,
                            kind: leep_core::FileKind::Regular,
                            size: 1,
                        },
                    )
                })
                .collect(),
            extra: Default::default(),
        };
        assert_eq!(changed_near(&cs, "src/auth"), Some("src/auth/token.rs"));
        assert_eq!(
            changed_near(&cs, "src/auth/token.rs"),
            Some("src/auth/token.rs")
        );
        assert_eq!(changed_near(&cs, "src"), Some("src/auth/token.rs"));
        assert_eq!(changed_near(&cs, "src/aut"), None);
        assert_eq!(changed_near(&cs, "docs"), None);
        assert_eq!(
            changed_near(&cs, "src/authx/a.rs/x"),
            Some("src/authx/a.rs")
        );
    }
}
