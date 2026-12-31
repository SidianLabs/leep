//! Open review refs that change the same files (ADR 0140).
//!
//! Each review ref's changed paths against its fork from the default ref
//! are worked out once per head and kept in memory only, under a byte
//! limit. A land on a review ref compares its own paths with those already
//! known and waits for nothing else: a ref not known yet (after a restart,
//! or evicted) is worked out in the background, at most [`WORKERS`] at a
//! time and only while foreground reads leave room, and shows on a later
//! command. Advisory: nothing here changes an answer, and a ref whose
//! history cannot be read is left out without failing anything.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash as _, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use leep_core::api::{
    Notice, NoticeText, ReviewOverlapsResponse, ReviewRefEntry, ReviewRefsResponse,
    REVIEW_REF_NOTICE,
};
use leep_core::{ChangesetId, Error, FileKind, Hash, RepoPath, Result};

use crate::blame_warm::WarmGate;
use crate::review_main_line::{Judged, MainLine};
use crate::Repo;

/// The refs compared: their names start with this.
pub const REVIEW_PREFIX: &str = "review/";
/// The longest a land's answer waits for its overlap notices.
pub const LAND_BUDGET: Duration = Duration::from_millis(50);
/// A ref last moved longer ago than this is not compared.
pub const RECENT_SECS: i64 = 14 * 86_400;
/// At most this many refs, the most recently moved, are compared.
pub const MAX_REFS: usize = 200;
/// Changed paths kept per ref; past this the ref's list is cut.
pub const MAX_PATHS: usize = 2_000;
/// Overlap notices per answer.
pub const MAX_NOTICES: usize = 3;
/// Shared paths named per notice.
pub const PATHS_PER_NOTICE: usize = leep_core::api::REVIEW_REF_PATHS;
/// Most shared paths one call compares with the default ref's head,
/// however many refs and paths there are. A path past it is not compared
/// and counts.
pub const MAX_COMPARED: usize = 64;
/// When a land's comparisons with the default ref's head stop, from when
/// its answer began: four fifths of the budget (40 ms of 50). They run
/// only after the notices are worked out as without them, and nothing
/// waits after this point, so a slow or failing store costs the notices
/// their comparisons, never the notices.
pub const fn compare_window(budget: Duration) -> Duration {
    Duration::from_nanos((budget.as_nanos() / 5 * 4) as u64)
}
/// How long `GET /v1/refs/{name}/overlaps` compares, from when the answer
/// began: no land waits for it, but `leep status` gives it 2 s.
pub const GET_COMPARE_WINDOW: Duration = Duration::from_millis(500);
/// Refs `GET /v1/review-refs` names unless asked for fewer.
pub const DEFAULT_REVIEW_REFS: usize = 20;
/// Answers of `GET /v1/review-refs` kept per (path, ref head, default
/// head); past it they are all dropped.
const MAX_NAMED: usize = 4_096;
/// Files one kept answer may hold; a larger one is worked out each time.
pub const MAX_NAMED_FILES: usize = 64;
/// Files `GET /v1/review-refs` compares with the default ref's head per
/// answer, within its [`GET_COMPARE_WINDOW`].
pub const REFS_COMPARED: usize = 1_000;
/// Background computations at once.
pub const WORKERS: usize = 2;
/// Refs waiting for the background; more are dropped and asked for again
/// by a later command.
const MAX_QUEUED: usize = 1_024;
/// The cache's byte limit unless the server sets one.
pub const DEFAULT_CACHE_BYTES: usize = 32 << 20;
/// How long a ref whose history could not be read stays left out before
/// it is tried again: a short store failure must not hide it for good.
pub const UNKNOWN_SECS: i64 = 300;
/// What an entry costs besides its name and paths.
const ENTRY_OVERHEAD: usize = 128;
const PATH_OVERHEAD: usize = 24;

/// A ref an answer names, before or after its comparison.
struct Found<'a> {
    name: &'a str,
    h: ChangesetId,
    actor: Option<String>,
    /// The shared files that count.
    both: Vec<String>,
}

/// What one answer's comparisons with the default ref's head may still do.
struct Compare {
    /// Paths it may still compare.
    left: usize,
    until: Instant,
    /// The default ref's head's files already read.
    on_default: HashMap<RepoPath, Option<(Hash, FileKind)>>,
}

/// What a server may set.
#[derive(Clone, Copy, Debug)]
struct Settings {
    /// Bytes the entries may take; 0 turns the feature off.
    limit: usize,
    /// The longest a land waits for its notices.
    budget: Duration,
    /// Changed paths read and kept per ref.
    max_paths: usize,
    /// Files `GET /v1/review-refs` compares per answer.
    refs_compared: usize,
}

/// The cache and background queue, shared by a repository's clones.
pub struct ReviewOverlaps {
    settings: Settings,
    pub(crate) state: Mutex<State>,
    /// Taken for each background computation; none free means foreground
    /// reads fill the server, and the background stops until asked again.
    gate: Mutex<Option<WarmGate>>,
    /// The default ref's recent line for each of its last few heads,
    /// newest first; a lock others wait on, so a new head is read once.
    pub(crate) main_lines: tokio::sync::Mutex<VecDeque<Arc<MainLine>>>,
    /// Changesets those reads looked at, for tests that count them.
    #[cfg(test)]
    pub(crate) main_line_reads: std::sync::atomic::AtomicUsize,
    /// Diff entries the last computation read, for tests that bound it.
    #[cfg(test)]
    pub(crate) last_read: std::sync::atomic::AtomicUsize,
}

impl Default for ReviewOverlaps {
    fn default() -> Self {
        ReviewOverlaps::new(DEFAULT_CACHE_BYTES)
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) entries: HashMap<String, Entry>,
    bytes: usize,
    clock: u64,
    pub(crate) queue: VecDeque<String>,
    queued: HashSet<String>,
    pub(crate) workers: usize,
    /// Per landing ref, the overlap set its last land was told of.
    shown: HashMap<String, u64>,
    /// Heads whose paths could not be read, logged once each.
    failed: HashSet<(String, ChangesetId)>,
    /// `GET /v1/review-refs`'s answer per (path, ref head, default head),
    /// for every caller: the ref's files there the default ref has
    /// otherwise, or `None` when the default ref holds the ref.
    pub(crate) named: HashMap<NamedKey, Option<Arc<[String]>>>,
}

/// (path, ref head, default ref head): what a `GET /v1/review-refs` answer
/// about one ref is kept by.
pub(crate) type NamedKey = (String, ChangesetId, ChangesetId);

#[derive(Clone)]
pub(crate) struct Entry {
    head: ChangesetId,
    pub(crate) view: View,
    /// Unix seconds after which the entry counts as not held.
    pub(crate) until: Option<i64>,
    /// Who made the move to `head`, from the ref log.
    actor: Option<String>,
    /// When, in unix seconds.
    moved_at: i64,
    /// Its paths were cut at the limit: past the last one kept, nothing
    /// is known.
    cut: bool,
    bytes: usize,
    used: u64,
}

/// What [`Repo::still_open`] found about a cached ref.
enum Still {
    /// With the copy of its tip on the default ref's line, if not all of it
    /// is held there, and whether all of it is there by a row or a claim.
    Open {
        reworked: Option<(ChangesetId, bool)>,
    },
    /// Not to be named this time.
    Skip,
    /// The default ref holds it.
    Held,
}

/// What [`Repo::changes_path`] found about one ref.
enum Checked {
    /// Open, with these files there that the caller may read and the
    /// default ref has otherwise, `uncompared` of them not compared.
    Open {
        files: Vec<String>,
        uncompared: u64,
        /// The default ref's changeset that claims to rework the tip.
        reworked: Option<ChangesetId>,
    },
    /// Every file there is as on the default ref.
    Same,
    /// The default ref holds it.
    Held,
    /// None of its files there may the caller read.
    Unreadable,
    /// Its check failed.
    Failed,
    /// It moved since the listing.
    Moved,
}

#[derive(Clone)]
pub(crate) enum View {
    /// The paths the ref changes against its fork, sorted, cut at
    /// [`MAX_PATHS`].
    Paths(Arc<[String]>),
    /// Held by the default ref, or not moved for [`RECENT_SECS`]: compared
    /// with nothing until it moves.
    Quiet,
    /// Its history could not be read: compared with nothing for
    /// [`UNKNOWN_SECS`].
    Unknown,
}

impl ReviewOverlaps {
    pub fn new(limit: usize) -> Self {
        ReviewOverlaps::with(Settings {
            limit,
            budget: LAND_BUDGET,
            max_paths: MAX_PATHS,
            refs_compared: REFS_COMPARED,
        })
    }

    fn with(settings: Settings) -> Self {
        ReviewOverlaps {
            settings,
            state: Mutex::default(),
            gate: Mutex::default(),
            main_lines: Default::default(),
            #[cfg(test)]
            main_line_reads: Default::default(),
            #[cfg(test)]
            last_read: Default::default(),
        }
    }

    /// Entries and bytes held now.
    pub fn held(&self) -> (usize, usize) {
        let st = self.state.lock().unwrap();
        (st.entries.len(), st.bytes)
    }

    fn get(&self, name: &str, head: ChangesetId) -> Option<Entry> {
        let mut st = self.state.lock().unwrap();
        st.clock += 1;
        let now = st.clock;
        let e = st.entries.get_mut(name).filter(|e| e.head == head)?;
        if e.until.is_some_and(|u| u <= now_secs()) {
            return None;
        }
        e.used = now;
        Some(e.clone())
    }

    fn insert(&self, name: &str, mut e: Entry) {
        let mut st = self.state.lock().unwrap();
        e.bytes = ENTRY_OVERHEAD
            + name.len()
            + match &e.view {
                View::Paths(p) => p.iter().map(|p| p.len() + PATH_OVERHEAD).sum(),
                _ => 0,
            };
        st.clock += 1;
        e.used = st.clock;
        if let Some(old) = st.entries.remove(name) {
            st.bytes -= old.bytes;
        }
        let limit = self.settings.limit;
        if e.bytes <= limit && e.until.is_none_or(|u| u > now_secs()) {
            while st.bytes + e.bytes > limit {
                let Some(victim) = st
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                let gone = st.entries.remove(&victim).expect("just found");
                st.bytes -= gone.bytes;
            }
            st.bytes += e.bytes;
            st.entries.insert(name.to_string(), e);
        }
        metrics::gauge!("leep_review_overlaps_cache_bytes").set(st.bytes as f64);
        metrics::gauge!("leep_review_overlaps_cache_entries").set(st.entries.len() as f64);
    }

    fn named(&self, key: &NamedKey) -> Option<Option<Arc<[String]>>> {
        self.state.lock().unwrap().named.get(key).cloned()
    }

    fn remember(&self, key: NamedKey, files: Option<Arc<[String]>>) {
        let mut st = self.state.lock().unwrap();
        if st.named.len() >= MAX_NAMED {
            st.named.clear();
        }
        st.named.insert(key, files);
    }

    /// Whether this is the first failure seen for `name` at `head`.
    fn first_failure(&self, name: &str, head: ChangesetId) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.failed.len() > 4 * MAX_QUEUED {
            st.failed.clear();
        }
        st.failed.insert((name.to_string(), head))
    }

    /// Whether a land of `name` should be told of the overlap set `key`
    /// (`None`: there is none); repeats of the same set are not.
    fn tell(&self, name: &str, key: Option<u64>) -> bool {
        let mut st = self.state.lock().unwrap();
        match key {
            None => {
                st.shown.remove(name);
                false
            }
            Some(k) => {
                if st.shown.len() > 4 * MAX_QUEUED && !st.shown.contains_key(name) {
                    st.shown.clear();
                }
                st.shown.insert(name.to_string(), k) != Some(k)
            }
        }
    }
}

/// Whether `name` is a ref this compares.
pub fn is_review_ref(name: &str) -> bool {
    name.starts_with(REVIEW_PREFIX) && name.len() > REVIEW_PREFIX.len()
}

/// The paths in both sorted lists, in order.
fn shared(a: &[String], b: &[String]) -> Vec<String> {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    small
        .iter()
        .filter(|p| large.binary_search(p).is_ok())
        .cloned()
        .collect()
}

/// The paths of sorted `paths` that are `path` or below it. They all sort
/// between `path` and `path` + `0`, the character after `/`.
fn at_or_below(paths: &[String], path: &str) -> Vec<String> {
    let past = format!("{path}0");
    let start = paths.partition_point(|p| p.as_str() < path);
    paths[start..]
        .iter()
        .take_while(|p| p.as_str() < past.as_str())
        .filter(|p| p.as_str() == path || p.strip_prefix(path).is_some_and(|r| r.starts_with('/')))
        .cloned()
        .collect()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn omitted(reason: &'static str) {
    metrics::counter!("leep_review_overlaps_omitted_total", "reason" => reason).increment(1);
}

/// Make the metrics show from the start, at zero.
pub fn register_metrics() {
    for reason in ["timeout", "error", "busy", "shutdown", "queue_full"] {
        metrics::counter!("leep_review_overlaps_omitted_total", "reason" => reason).increment(0);
    }
    metrics::counter!("leep_review_overlaps_misses_total").increment(0);
    metrics::counter!("leep_review_overlaps_computed_total").increment(0);
    metrics::gauge!("leep_review_overlaps_cache_bytes").set(0.0);
    metrics::gauge!("leep_review_overlaps_cache_entries").set(0.0);
}

impl Repo {
    /// Keep at most `bytes` of review refs' changed paths for overlap
    /// notices (ADR 0140); 0 turns them off.
    pub fn with_review_overlap_cache(mut self, bytes: usize) -> Self {
        let mut s = self.review_overlaps.settings;
        s.limit = bytes;
        self.review_overlaps = Arc::new(ReviewOverlaps::with(s));
        self
    }

    /// Let a land wait up to `budget` for its overlap notices instead of
    /// [`LAND_BUDGET`]: for tests on slow machines.
    pub fn with_review_overlap_budget(mut self, budget: Duration) -> Self {
        let mut s = self.review_overlaps.settings;
        s.budget = budget;
        self.review_overlaps = Arc::new(ReviewOverlaps::with(s));
        self
    }

    /// Read and keep at most `n` changed paths per ref.
    #[cfg(test)]
    pub(crate) fn with_review_overlap_max_paths(mut self, n: usize) -> Self {
        let mut s = self.review_overlaps.settings;
        s.max_paths = n;
        self.review_overlaps = Arc::new(ReviewOverlaps::with(s));
        self
    }

    /// Compare at most `n` files per `GET /v1/review-refs` answer.
    #[cfg(test)]
    pub(crate) fn with_review_refs_compared(mut self, n: usize) -> Self {
        let mut s = self.review_overlaps.settings;
        s.refs_compared = n;
        self.review_overlaps = Arc::new(ReviewOverlaps::with(s));
        self
    }

    /// Take a permit from `gate` for each background computation, so it
    /// runs only while foreground reads leave one free.
    pub fn set_review_overlap_gate(&self, gate: WarmGate) {
        *self.review_overlaps.gate.lock().unwrap() = Some(gate);
    }

    pub fn review_overlaps(&self) -> &ReviewOverlaps {
        &self.review_overlaps
    }

    fn overlaps_apply(&self, name: &str) -> bool {
        self.review_overlaps.settings.limit > 0 && is_review_ref(name) && name != self.default_ref()
    }

    /// The overlap notices for a land that moved `name` to `head`, if they
    /// are ready within [`LAND_BUDGET`]; nothing for a ref that is not a
    /// review ref, for the default ref, and for a set already told.
    pub async fn review_overlap_notices(
        &self,
        name: &str,
        head: ChangesetId,
        principal: Option<&str>,
    ) -> Vec<Notice> {
        if !self.overlaps_apply(name) {
            return Vec::new();
        }
        let budget = self.review_overlaps.settings.budget;
        let compare_until = Instant::now() + compare_window(budget);
        let work = self.overlaps_of(name, head, principal, compare_until);
        let found = match tokio::time::timeout(budget, work).await {
            Ok(Ok((found, _))) => found,
            Ok(Err(e)) => {
                tracing::warn!(target: "leep::review_overlaps", %name, error = %e, "overlaps left out");
                omitted("error");
                return Vec::new();
            }
            Err(_) => {
                // Its own paths may be what took long: the background
                // finishes them for the next land.
                omitted("timeout");
                self.queue_review_ref(name);
                return Vec::new();
            }
        };
        let key = (!found.is_empty()).then(|| {
            let mut h = DefaultHasher::new();
            for n in &found {
                n.untrusted.title.hash(&mut h);
                n.untrusted.paths.hash(&mut h);
            }
            h.finish()
        });
        if self.review_overlaps.tell(name, key) {
            found
        } else {
            Vec::new()
        }
    }

    /// `GET /v1/refs/{name}/overlaps`: the same comparison for the ref's
    /// current head, with no budget on working out its own paths and no
    /// "told once" memory; comparisons stop [`GET_COMPARE_WINDOW`] after
    /// it began.
    pub async fn review_overlaps_for(
        &self,
        name: &str,
        principal: Option<&str>,
    ) -> Result<ReviewOverlapsResponse> {
        let compare_until = Instant::now() + GET_COMPARE_WINDOW;
        let head = self.meta().get_ref(name).await?;
        let Some(h) = head.filter(|_| self.overlaps_apply(name)) else {
            return Ok(ReviewOverlapsResponse {
                head,
                ..Default::default()
            });
        };
        let (notices, pending) = self.overlaps_of(name, h, principal, compare_until).await?;
        Ok(ReviewOverlapsResponse {
            head,
            notices,
            pending,
        })
    }

    /// `GET /v1/review-refs?path=p`: the open review refs that change
    /// `path` or a path below it, the most recently moved first, by the
    /// rules of the overlap notices. Only refs already worked out are
    /// looked at; the others are queued and the answer says `pending`.
    /// Refs are checked, past `limit` too, until [`GET_COMPARE_WINDOW`]
    /// after the answer began; open refs past `limit`, refs not reached
    /// and refs whose check failed are counted in `more`, never named
    /// unchecked.
    pub async fn review_refs_for(
        &self,
        path: &str,
        limit: Option<usize>,
        principal: Option<&str>,
    ) -> Result<ReviewRefsResponse> {
        let until = Instant::now() + GET_COMPARE_WINDOW;
        let path = leep_core::path::normalize(path);
        let path = path.as_ref();
        if path.is_empty() {
            return Err(Error::Invalid(
                "review refs: name a file or directory in `path`".into(),
            ));
        }
        RepoPath::new(path)?;
        let limit = limit.unwrap_or(DEFAULT_REVIEW_REFS).clamp(1, MAX_REFS);
        let mut out = ReviewRefsResponse::default();
        if self.review_overlaps.settings.limit == 0 {
            return Ok(out);
        }
        let cache = &self.review_overlaps;
        let refs = self.meta().list_refs().await?;
        let now = now_secs();
        let past = format!("{path}0");
        let mut candidates = Vec::new();
        let mut missing = 0;
        for (r, h) in &refs {
            if !self.overlaps_apply(r) {
                continue;
            }
            let Some(e) = cache.get(r, *h) else {
                missing += 1;
                self.queue_review_ref(r);
                continue;
            };
            let View::Paths(paths) = &e.view else {
                continue;
            };
            if now - e.moved_at > RECENT_SECS {
                continue;
            }
            // A ref or file the caller may not read is not counted either:
            // a count would tell that it exists.
            let readable =
                |p: &str| crate::reads::may_read(principal, crate::reads::ReadAt::Ref(r), p);
            // Paths past the last one kept may be at or below `path`.
            let hides = e.cut && paths.last().is_some_and(|l| l.as_str() < past.as_str());
            let under = at_or_below(paths, path);
            if under.iter().any(|p| readable(p)) {
                candidates.push((r.as_str(), *h, under, hides, e));
            } else if hides && readable(path) {
                out.cut += 1;
            }
        }
        if missing > 0 {
            metrics::counter!("leep_review_overlaps_misses_total").increment(missing);
        }
        out.pending = missing > 0;
        candidates.sort_by(|a, b| b.4.moved_at.cmp(&a.4.moved_at).then(a.0.cmp(b.0)));
        let default_head = self.meta().get_ref(self.default_ref()).await?;
        let mut compare = Compare {
            left: self.review_overlaps.settings.refs_compared,
            until,
            on_default: HashMap::new(),
        };
        let mut rest = candidates.into_iter();
        for (r, h, under, hides, e) in rest.by_ref() {
            let (actor, moved_at) = (e.actor.clone(), e.moved_at);
            let check =
                self.changes_path(r, h, e, under, path, default_head, principal, &mut compare);
            // A check whose answer is known (cached) is taken even past the
            // time: polled once before the deadline is looked at.
            match tokio::time::timeout_at(until, check).await {
                Ok(Checked::Open {
                    files,
                    uncompared,
                    reworked,
                }) => {
                    out.cut += u64::from(hides);
                    if out.refs.len() < limit {
                        out.refs.push(ReviewRefEntry {
                            name: r.to_string(),
                            head: h,
                            actor,
                            moved_at,
                            count: u64::try_from(files.len()).unwrap_or(u64::MAX),
                            paths: files.into_iter().take(PATHS_PER_NOTICE).collect(),
                            uncompared,
                            cut: hides,
                            reworked,
                        });
                    } else {
                        out.more += 1;
                    }
                }
                // Its kept files are as on the default ref, but a cut may
                // hide others.
                Ok(Checked::Same) => out.cut += u64::from(hides),
                Ok(Checked::Held | Checked::Unreadable) => {}
                Ok(Checked::Failed) => out.more += 1,
                Ok(Checked::Moved) => out.pending = true,
                Err(_) => {
                    out.more += 1;
                    break;
                }
            }
        }
        out.more += rest.len() as u64;
        Ok(out)
    }

    /// What open ref `r`, cached at `h` as `e`, does to the files at or
    /// below `path` (`under`, from the cache, not filtered for the
    /// caller): the ones the default ref has otherwise, of those the
    /// caller may read. The answer before that filter is kept per (path,
    /// head, default head) once every file was compared and while it holds
    /// at most [`MAX_NAMED_FILES`], so one caller's answer is never another's.
    #[allow(clippy::too_many_arguments)]
    async fn changes_path(
        &self,
        r: &str,
        h: ChangesetId,
        e: Entry,
        under: Vec<String>,
        path: &str,
        default_head: Option<ChangesetId>,
        principal: Option<&str>,
        compare: &mut Compare,
    ) -> Checked {
        let cache = &self.review_overlaps;
        let shown = |files: &[String], not: &[String], reworked: Option<ChangesetId>| -> Checked {
            let readable =
                |p: &String| crate::reads::may_read(principal, crate::reads::ReadAt::Ref(r), p);
            if !under.iter().any(readable) {
                return Checked::Unreadable;
            }
            let not: HashSet<&String> = not.iter().collect();
            let files: Vec<String> = files.iter().filter(|p| readable(p)).cloned().collect();
            if files.is_empty() {
                return Checked::Same;
            }
            let uncompared = files.iter().filter(|p| not.contains(p)).count();
            // The copy is a changeset on the default ref: named only to a
            // caller who may read there what it is named for.
            let reworked = reworked.filter(|c| {
                files.iter().all(|p| {
                    crate::reads::may_read(principal, crate::reads::ReadAt::Changeset(*c), p)
                })
            });
            Checked::Open {
                files,
                uncompared: u64::try_from(uncompared).unwrap_or(u64::MAX),
                reworked,
            }
        };
        let Some(d) = default_head else {
            return shown(&under, &under, None);
        };
        let failed = |err: Error| {
            if cache.first_failure(r, h) {
                tracing::warn!(target: "leep::review_overlaps", name = %r, error = %err, "ref left out");
            }
            Checked::Failed
        };
        let key = (path.to_string(), h, d);
        if let Some(known) = cache.named(&key) {
            return match known {
                None => Checked::Held,
                Some(files) => {
                    let reworked = match self.judged(r, h, d).await {
                        Judged::Reworked { copy, .. } => Some(copy),
                        Judged::Held | Judged::Open => None,
                    };
                    shown(&files, &[], reworked)
                }
            };
        }
        let reworked = match self.held_or_moved(r, h, Some(d)).await {
            Ok(Still::Open { reworked }) => reworked.map(|(copy, _)| copy),
            Ok(Still::Skip) => return Checked::Moved,
            Ok(Still::Held) => {
                cache.insert(
                    r,
                    Entry {
                        view: View::Quiet,
                        ..e
                    },
                );
                cache.remember(key, None);
                return Checked::Held;
            }
            Err(err) => return failed(err),
        };
        let (files, not) = self.not_on_default(under.clone(), h, d, compare).await;
        if not.is_empty() && files.len() <= MAX_NAMED_FILES {
            cache.remember(key, Some(files.clone().into()));
        }
        shown(&files, &not, reworked)
    }

    /// The notices for `name` at `head`, and whether some refs were not
    /// compared because their paths are not known yet. Shared files are
    /// compared with the default ref's head until `compare_until`.
    async fn overlaps_of(
        &self,
        name: &str,
        head: ChangesetId,
        principal: Option<&str>,
        compare_until: Instant,
    ) -> Result<(Vec<Notice>, bool)> {
        let cache = &self.review_overlaps;
        let mine = match cache.get(name, head) {
            Some(e) => e,
            None => {
                let e = self.review_ref_entry(name, head).await;
                cache.insert(name, e.clone());
                e
            }
        };
        let View::Paths(mine) = mine.view else {
            return Ok((Vec::new(), false));
        };
        let refs = self.meta().list_refs().await?;
        let now = now_secs();
        let mut candidates = Vec::new();
        let mut missing = 0;
        for (r, h) in &refs {
            if r == name || !self.overlaps_apply(r) {
                continue;
            }
            match cache.get(r, *h) {
                Some(e) => {
                    if matches!(e.view, View::Paths(_)) && now - e.moved_at <= RECENT_SECS {
                        candidates.push((r.as_str(), *h, e));
                    }
                }
                None => {
                    missing += 1;
                    self.queue_review_ref(r);
                }
            }
        }
        if missing > 0 {
            metrics::counter!("leep_review_overlaps_misses_total").increment(missing);
        }
        candidates.sort_by(|a, b| b.2.moved_at.cmp(&a.2.moved_at).then(a.0.cmp(b.0)));
        candidates.truncate(MAX_REFS);
        let default_head = self.meta().get_ref(self.default_ref()).await?;
        // Step 1, as without comparisons: the first refs still open.
        let mut rest = candidates.into_iter();
        let mut found: Vec<Found> = Vec::new();
        while found.len() < MAX_NOTICES {
            let Some((r, h, e)) = rest.next() else {
                break;
            };
            if let Some(f) = self
                .open_overlap(r, h, e, &mine, head, default_head, principal)
                .await
            {
                found.push(f);
            }
        }
        // Step 2: a file the default ref already has as the other ref has
        // it is not work in flight (it landed some other way: a copy, a
        // hand resolution, the same edit made twice). Compared only on what
        // step 1 found and only until `compare_until`; a ref left with no
        // file gives its place to the next candidate, found under the same
        // limit. Past the limit nothing waits, so the land's own timeout
        // fires only where it would without comparisons.
        if let Some(d) = default_head {
            let mut compare = Compare {
                left: MAX_COMPARED,
                until: compare_until,
                on_default: HashMap::new(),
            };
            let mut i = 0;
            while Instant::now() < compare_until {
                if i == found.len() {
                    if found.len() == MAX_NOTICES {
                        break;
                    }
                    let Some((r, h, e)) = rest.next() else {
                        break;
                    };
                    let next = self.open_overlap(r, h, e, &mine, head, default_head, principal);
                    match tokio::time::timeout_at(compare_until, next).await {
                        Ok(Some(f)) => found.push(f),
                        Ok(None) => {}
                        Err(_) => break,
                    }
                    continue;
                }
                let f = &mut found[i];
                let both = std::mem::take(&mut f.both);
                f.both = self.not_on_default(both, f.h, d, &mut compare).await.0;
                if f.both.is_empty() {
                    found.remove(i);
                } else {
                    i += 1;
                }
            }
        }
        let out = found
            .into_iter()
            .map(|f| {
                // Every shared file counts; only the first few are named.
                let n_shared = u64::try_from(f.both.len()).unwrap_or(u64::MAX);
                Notice {
                    level: REVIEW_REF_NOTICE.to_string(),
                    session: None,
                    principal: f.actor,
                    changeset: None,
                    count: Some(n_shared),
                    by: None,
                    similarity: None,
                    via: None,
                    landed_on: None,
                    item: None,
                    stacked: None,
                    untrusted: NoticeText {
                        title: f.name.to_string(),
                        path: f.both.first().cloned(),
                        paths: f.both.into_iter().take(PATHS_PER_NOTICE).collect(),
                        ..Default::default()
                    },
                }
            })
            .collect();
        Ok((out, missing > 0))
    }

    /// Candidate `r` (cached at `h` as `e`) as a notice for a land of
    /// `name`'s `head` with paths `mine`, before any comparison: the files
    /// both change that the caller may read, if `r` is still open.
    #[allow(clippy::too_many_arguments)]
    async fn open_overlap<'a>(
        &self,
        r: &'a str,
        h: ChangesetId,
        e: Entry,
        mine: &[String],
        head: ChangesetId,
        default_head: Option<ChangesetId>,
        principal: Option<&str>,
    ) -> Option<Found<'a>> {
        let View::Paths(theirs) = &e.view else {
            return None;
        };
        let both: Vec<String> = shared(mine, theirs)
            .into_iter()
            .filter(|p| crate::reads::may_read(principal, crate::reads::ReadAt::Ref(r), p))
            .collect();
        if both.is_empty() {
            return None;
        }
        let cache = &self.review_overlaps;
        match self.still_open(r, h, head, default_head).await {
            Ok(Still::Open { .. }) => Some(Found {
                name: r,
                h,
                actor: e.actor,
                both,
            }),
            Ok(Still::Skip) => None,
            Ok(Still::Held) => {
                // The default ref took it after it was worked out: no
                // later land asks again until it moves.
                cache.insert(
                    r,
                    Entry {
                        view: View::Quiet,
                        ..e
                    },
                );
                None
            }
            Err(err) => {
                // One ref's damaged history drops that ref only.
                if cache.first_failure(r, h) {
                    tracing::warn!(target: "leep::review_overlaps", name = %r, error = %err, "ref left out");
                }
                None
            }
        }
    }

    /// `paths` less those whose file (content and kind; absent on both
    /// counts as equal) is the same at `h` and at `default_head`. Each side
    /// is read in one batch ([`Repo::files_at`]); the default ref's side is
    /// kept for the next ref. A path past `c.left`, a read that fails, or
    /// one not done by `c.until` keeps its paths; they are also answered
    /// apart, as not compared.
    async fn not_on_default(
        &self,
        paths: Vec<String>,
        h: ChangesetId,
        default_head: ChangesetId,
        c: &mut Compare,
    ) -> (Vec<String>, Vec<String>) {
        let take = paths.len().min(c.left);
        c.left -= take;
        let asked: Vec<RepoPath> = paths[..take]
            .iter()
            .filter_map(|p| RepoPath::new(p.as_str()).ok())
            .collect();
        if asked.is_empty() || Instant::now() >= c.until {
            return (paths.clone(), paths);
        }
        let Some(theirs) = self.files_until(h, &asked, c.until).await else {
            return (paths.clone(), paths);
        };
        let need: Vec<RepoPath> = asked
            .iter()
            .filter(|p| !c.on_default.contains_key(*p))
            .cloned()
            .collect();
        if !need.is_empty() {
            let Some(got) = self.files_until(default_head, &need, c.until).await else {
                return (paths.clone(), paths);
            };
            c.on_default.extend(got);
        }
        let (mut left, mut not) = (Vec::new(), Vec::new());
        for p in paths {
            let same = RepoPath::new(p.as_str())
                .ok()
                .and_then(|path| Some(theirs.get(&path)? == c.on_default.get(&path)?));
            match same {
                Some(true) => {}
                Some(false) => left.push(p),
                None => {
                    not.push(p.clone());
                    left.push(p);
                }
            }
        }
        (left, not)
    }

    /// Content and kind of `paths` at `id`, `None` for a path with no file;
    /// `None` in all when the read fails or is not done by `until`.
    async fn files_until(
        &self,
        id: ChangesetId,
        paths: &[RepoPath],
        until: Instant,
    ) -> Option<HashMap<RepoPath, Option<(Hash, FileKind)>>> {
        let ids = [id];
        let read = Repo::under(
            &ids,
            Box::pin(async {
                let root = self.root_tree(id).await?;
                let refs: Vec<&RepoPath> = paths.iter().collect();
                self.files_at(root, &refs).await
            }),
        );
        let files = tokio::time::timeout_at(until, read).await.ok()?.ok()?;
        Some(
            files
                .into_iter()
                .map(|(p, f)| (p, f.map(|f| (f.content, f.kind))))
                .collect(),
        )
    }

    /// Whether `r`, cached at `h`, is still worth naming to a land of
    /// `head`: not below or above it in one stack, not held by the default
    /// ref (directly or by a squash), and still at `h` now.
    async fn still_open(
        &self,
        r: &str,
        h: ChangesetId,
        head: ChangesetId,
        default_head: Option<ChangesetId>,
    ) -> Result<Still> {
        if self.is_ancestor(h, head).await? || self.is_ancestor(head, h).await? {
            return Ok(Still::Skip);
        }
        match self.held_or_moved(r, h, default_head).await? {
            // Every changeset of it is on the default ref's line, by a row
            // or a claim: what it overlaps is there already.
            Still::Open {
                reworked: Some((_, true)),
            } => Ok(Still::Skip),
            still => Ok(still),
        }
    }

    /// Whether `r`, cached at `h`, is held by the default ref (directly;
    /// once the store knows every squash's holds, by a squash: ADR 0129;
    /// or by the server's copies of all of it on its recent line: ADR
    /// 0154), has moved since, or is still open.
    async fn held_or_moved(
        &self,
        r: &str,
        h: ChangesetId,
        default_head: Option<ChangesetId>,
    ) -> Result<Still> {
        if let Some(d) = default_head {
            if self.merge_bases(d, h).await?.contains(&h) {
                return Ok(Still::Held);
            }
        }
        if self.meta().get_ref(r).await? != Some(h) {
            self.queue_review_ref(r);
            return Ok(Still::Skip);
        }
        let reworked = match default_head {
            Some(d) => match self.judged(r, h, d).await {
                Judged::Held => return Ok(Still::Held),
                Judged::Reworked { copy, all } => Some((copy, all)),
                Judged::Open => None,
            },
            None => None,
        };
        Ok(Still::Open { reworked })
    }

    /// [`Repo::judge_on_main_line`] for `r` at `h`. The ref is open as far
    /// as anything else knows, so a line that could not be read leaves it
    /// open, with the failure logged once per head.
    async fn judged(&self, r: &str, h: ChangesetId, d: ChangesetId) -> Judged {
        match self.judge_on_main_line(h, d).await {
            Ok(j) => j,
            Err(err) => {
                if self
                    .review_overlaps
                    .first_failure(&format!("{r} (line)"), h)
                {
                    tracing::warn!(target: "leep::review_overlaps", name = %r, error = %err, "the default ref's line not read");
                }
                Judged::Open
            }
        }
    }

    /// Work out `name`'s entry at `head`. Never fails: an unreadable
    /// history gives [`View::Unknown`], logged once per head.
    async fn review_ref_entry(&self, name: &str, head: ChangesetId) -> Entry {
        let entry = |view, actor, moved_at, until| Entry {
            head,
            view,
            until,
            actor,
            moved_at,
            cut: false,
            bytes: 0,
            used: 0,
        };
        match self.review_ref_view(name, head).await {
            Ok((view, actor, moved_at, keep, cut)) => {
                metrics::counter!("leep_review_overlaps_computed_total").increment(1);
                // An answer that holds only for now (no default ref yet)
                // is used once and not kept.
                Entry {
                    cut,
                    ..entry(view, actor, moved_at, (!keep).then(now_secs))
                }
            }
            Err(err) => {
                if self.review_overlaps.first_failure(name, head) {
                    tracing::warn!(target: "leep::review_overlaps", %name, error = %err, "paths not read");
                    omitted("error");
                }
                let now = now_secs();
                entry(View::Unknown, None, now, Some(now + UNKNOWN_SECS))
            }
        }
    }

    async fn review_ref_view(
        &self,
        name: &str,
        head: ChangesetId,
    ) -> Result<(View, Option<String>, i64, bool, bool)> {
        let last = self.meta().ref_log(Some(name), None, 1).await?;
        let (actor, moved_at) = match last.into_iter().next() {
            Some(l) if l.new == Some(head) => (l.actor, l.time),
            _ => (None, now_secs()),
        };
        if now_secs() - moved_at > RECENT_SECS {
            return Ok((View::Quiet, actor, moved_at, true, false));
        }
        let Some(default_head) = self.meta().get_ref(self.default_ref()).await? else {
            return Ok((View::Quiet, actor, moved_at, false, false));
        };
        let bases = self.merge_bases(default_head, head).await?;
        if bases.contains(&head) {
            return Ok((View::Quiet, actor, moved_at, true, false));
        }
        let fork = bases.first().copied();
        // One page, in path order: an unrelated or huge history is read
        // only as far as the paths kept.
        let max = self.review_overlaps.settings.max_paths;
        let page = self
            .diff_page(fork, head, "", None, Some(max), None)
            .await?;
        #[cfg(test)]
        self.review_overlaps
            .last_read
            .store(page.entries.len(), std::sync::atomic::Ordering::SeqCst);
        let mut paths: Vec<String> = page
            .entries
            .into_iter()
            .map(|d| d.path.as_str().to_string())
            .collect();
        paths.sort();
        paths.dedup();
        let cut = page.next.is_some() || paths.len() > max;
        paths.truncate(max);
        Ok((View::Paths(paths.into()), actor, moved_at, true, cut))
    }

    /// Ask the background to work out `name` at its current head.
    fn queue_review_ref(&self, name: &str) {
        let cache = &self.review_overlaps;
        let spawn = {
            let mut st = cache.state.lock().unwrap();
            if !st.queued.contains(name) {
                if st.queue.len() >= MAX_QUEUED {
                    drop(st);
                    omitted("queue_full");
                    return;
                }
                st.queue.push_back(name.to_string());
                st.queued.insert(name.to_string());
            }
            let spawn = st.workers < WORKERS && st.workers < st.queue.len();
            if spawn {
                st.workers += 1;
            }
            spawn
        };
        if spawn {
            let repo = self.clone();
            tokio::spawn(async move { repo.review_overlap_worker().await });
        }
    }

    async fn review_overlap_worker(&self) {
        let cache = &self.review_overlaps;
        // Counted down however the worker ends, a panic included, so the
        // background can always start again.
        struct Slot<'a>(&'a ReviewOverlaps);
        impl Drop for Slot<'_> {
            fn drop(&mut self) {
                let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                st.workers -= 1;
            }
        }
        let _slot = Slot(cache);
        loop {
            if self.shutting_down() {
                omitted("shutdown");
                break;
            }
            let gate = cache.gate.lock().unwrap().clone();
            let hold = match gate {
                Some(g) => match g() {
                    Some(h) => Some(h),
                    None => {
                        // Foreground reads fill the server: stop; the next
                        // command that misses a ref starts again.
                        omitted("busy");
                        break;
                    }
                },
                None => None,
            };
            let Some(name) = ({
                let mut st = cache.state.lock().unwrap();
                let n = st.queue.pop_front();
                if let Some(n) = &n {
                    st.queued.remove(n);
                }
                n
            }) else {
                break;
            };
            match self.meta().get_ref(&name).await {
                Ok(Some(h)) => {
                    if cache.get(&name, h).is_none() {
                        let e = self.review_ref_entry(&name, h).await;
                        cache.insert(&name, e);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(target: "leep::review_overlaps", %name, error = %err, "ref not read");
                    omitted("error");
                }
            }
            drop(hold);
        }
    }
}
