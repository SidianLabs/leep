//! `leep status`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use leep_core::api::{
    NoteEntry, Notice, RenameEntry, ReviewOverlapsResponse, FEATURE_REVIEW_OVERLAPS,
};
use leep_core::coord::{ancestors, declared_path, MAX_NOTE_FILTER_ANCHORS, MAX_NOTE_FILTER_PATHS};
use leep_core::outln;
use leep_core::rename::RenameOptions;
use leep_core::ChangesetId;
use serde::Serialize;

use super::{print_json, Ctx};
use crate::client::NOTICE_TIMEOUT;
use crate::error::ErrorKind;
use crate::error::Result;
use crate::fmt::{one_line, plural, rename_line, short};
use crate::own_commits;
use crate::status::{status, working_renames, working_renames_whole, Change, Outside, Status};

/// What status says of a command cut off part-way.
#[derive(Clone, Serialize)]
struct CutOff {
    message: String,
    hint: Option<String>,
    note: &'static str,
}

/// Status compares with the base only, which a cut-off move has not reached.
const CUT_OFF_NOTE: &str = "until it is finished, the changes listed may include files that \
     command wrote before it was cut off; status cannot tell those from your own edits";

#[derive(Serialize)]
struct Report<'a> {
    base: Option<String>,
    target_ref: String,
    /// A command cut off part-way: what the refusal of other commands says.
    #[serde(skip_serializing_if = "Option::is_none")]
    cut_off: Option<CutOff>,
    changes: Vec<Entry>,
    /// Files left out because their names are not UTF-8, escaped
    /// (`\xNN` for each byte that is not).
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    not_utf8: &'a [String],
    /// Untracked files that could not be read: a commit refuses them.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    unreadable_files: &'a [String],
    /// Untracked folders that could not be listed, each ending in `/`.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    unreadable_folders: &'a [String],
    stashes: usize,
    /// A merge waiting for its commit: the changeset being merged in.
    #[serde(skip_serializing_if = "Option::is_none")]
    merging: Option<String>,
    /// A cherry-pick or revert waiting for its commit: the changeset it is
    /// about, and which of the two it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    picking: Option<Picking>,
    /// The uncommitted changes the merge, cherry-pick or revert went on
    /// with: the commit that ends it leaves them out (ADR 0019).
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    kept_aside: &'a [String],
    /// A `leep restack` stopped here, or about to make its ref.
    #[serde(skip_serializing_if = "Option::is_none")]
    restacking: Option<&'a crate::state::RestackState>,
    /// A land that stopped on conflicts and was rebased here: what it tried
    /// to land, and where. The next `leep land` that lands ends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    resolving: Option<&'a crate::state::ResolvingLand>,
    /// The clean changes outside a sparse working copy's prefixes that the
    /// open merge, pick, revert or land resolution carries, letter by path
    /// (`M` written, `D` removed), as recorded when it started; its commit
    /// asks the server for them again (ADR 0145).
    #[serde(skip_serializing_if = "Option::is_none")]
    outside: Option<&'a std::collections::BTreeMap<String, String>>,
    /// A bisect in progress (`.leep/bisect.json`).
    #[serde(skip_serializing_if = "Option::is_none")]
    bisecting: Option<Bisecting>,
    /// Set by `leep private on` (`.leep/private.json`): commands that write
    /// to the server refuse here.
    #[serde(skip_serializing_if = "Option::is_none")]
    private: Option<crate::private::Mark>,
    /// Whether the base is in the target ref's history; `None` when the
    /// server could not be asked or the ref does not exist.
    on_target: Option<bool>,
    /// Commits between the base and where it leaves the target's history.
    ahead: Option<u64>,
    /// How many of `ahead` are not on `main` either: after a rebase onto
    /// `main` most of `ahead` is what others landed there. Absent when the
    /// target is `main`. A generation difference like `ahead`, so it also
    /// counts what a merge of another unlanded branch brought in.
    #[serde(skip_serializing_if = "Option::is_none")]
    ahead_not_on_main: Option<u64>,
    /// The branch's own commits, exactly: those on the base's first-parent
    /// chain that neither the target nor `main` holds ([`own_commits`]).
    /// A merge counts as one, and what it brings in not at all. Absent when
    /// the server could not say within [`NOTES_WITHIN`] or the history is
    /// too long for two log pages.
    #[serde(skip_serializing_if = "Option::is_none")]
    ahead_own: Option<u64>,
    /// Commits the target gained since the base left its history, when the
    /// two have diverged; or, with `on_target` true, commits its head is
    /// ahead of the base (absent if the server could not say within
    /// [`behind_within`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    behind: Option<u64>,
    /// On a branch: commits `main` gained since the base left its history,
    /// which `leep merge main` brings in (`leep sync` does not: it follows
    /// the target). Absent on `main`, when `main` holds the base or has
    /// nothing new, and when the server could not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    main_ahead: Option<u64>,
    /// Deleted and added files that look like one moved file. `changes` still
    /// lists both paths, so readers that ignore this see what they always did.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    renames: Vec<RenameEntry>,
    /// Open notes on the changed files or the directories above them, with
    /// no title or body (`leep note list PATH` shows those). Absent when
    /// there are none, or the server could not say within 2 s.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<StatusNote>,
    /// On a review ref, the other open review refs that change the same
    /// files (ADR 0140), as `review_ref` notices. Absent outside a review
    /// ref, offline, and from a server without the feature.
    #[serde(skip_serializing_if = "Option::is_none")]
    review_overlaps: Option<Vec<Notice>>,
    /// The server is still comparing some refs, so `review_overlaps` may
    /// grow if asked later. Left out when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    review_overlaps_pending: bool,
    /// In a sparse working copy, the untracked files outside its prefixes
    /// that no ignore rule matches: `leep commit` leaves them out. Absent
    /// when there are none, and in a full working copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    untracked_outside: Option<Outside>,
    /// The newest commit a switch or checkout here left behind for the
    /// target ref that the ref does not hold, with how many more there
    /// are (`leep branch --left` lists them). Absent when there is none,
    /// when the server could not say within 1 s, and while a merge, pick,
    /// restack, land resolution or bisect is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    left_behind: Option<super::branch::LeftFor>,
    /// Commits a move recorded as left behind and never checked against
    /// the refs: one ended just after it moved, or one the server did not
    /// answer. Asks nothing; `leep branch --left` checks them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    left_unchecked: Vec<leep_core::ChangesetId>,
    /// The server did not answer all of status's questions within
    /// [`status_within`], or answered one that it was too busy: what it
    /// would have added is left out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    server_late: bool,
}

#[derive(Serialize)]
struct StatusNote {
    id: u64,
    /// The file or directory the note is on, as the server lists it under
    /// `untrusted`.
    path: String,
    kind: String,
    trust: String,
    stale: Option<bool>,
    endorsed: bool,
}

impl From<&NoteEntry> for StatusNote {
    fn from(n: &NoteEntry) -> Self {
        StatusNote {
            id: n.id,
            path: n.untrusted.anchor.clone(),
            kind: n.kind.clone(),
            trust: n.trust.clone(),
            stale: n.stale,
            endorsed: n.endorsed,
        }
    }
}

/// How long status waits for the notes on the changed files.
const NOTES_WITHIN: Duration = Duration::from_secs(2);

/// The open notes on the changed files, in one request. Best effort, like
/// [`relation`]: offline, slow, failing or older servers give none. A
/// server from before repeated `path` parameters refuses two or more (400),
/// so it never answers for the first path alone. A private checkout
/// (`marked`) asks nothing: the request would name its changed files to
/// the server, which is what the mark keeps there.
fn changed_notes(ctx: &Ctx, asking: &Asking, st: &Status, marked: bool) -> AskedNotes {
    if marked {
        return notes_paths(std::iter::empty());
    }
    let asked = notes_paths(st.entries.iter().map(|e| e.path.as_str()));
    let notes = if asked.paths.is_empty() {
        Vec::new()
    } else {
        let judged = ctx.wc.state.base.map(|b| b.to_string());
        asking
            .ask(NOTES_WITHIN, |t| {
                ctx.client.notes_on(&asked.paths, judged.as_deref(), t)
            })
            .map(|r| r.notes)
            .unwrap_or_default()
    };
    AskedNotes { notes, ..asked }
}

/// The notes status asked for, and over how many of the changed files.
struct AskedNotes {
    /// The changed paths asked about, as the server normalizes them.
    paths: Vec<String>,
    /// How many distinct changed paths there were.
    of: usize,
    notes: Vec<NoteEntry>,
}

/// The changed paths to ask about, sorted, as the server normalizes them
/// (so ` a.rs` asks about `a.rs`), and only the first ones that fit both
/// caps of one request: [`MAX_NOTE_FILTER_PATHS`] paths and
/// [`MAX_NOTE_FILTER_ANCHORS`] anchors (the paths and the directories
/// above them). Past either the request would be refused whole.
fn notes_paths<'a>(changed: impl Iterator<Item = &'a str>) -> AskedNotes {
    let mut all: Vec<String> = changed
        .map(declared_path)
        .filter(|p| !p.is_empty())
        .collect();
    all.sort_unstable();
    all.dedup();
    let mut anchors: HashSet<String> = HashSet::new();
    let mut paths = Vec::new();
    for p in &all {
        if paths.len() == MAX_NOTE_FILTER_PATHS {
            break;
        }
        let new: Vec<&str> = std::iter::once(p.as_str())
            .chain(ancestors(p))
            .filter(|a| !anchors.contains(*a))
            .collect();
        if anchors.len() + new.len() > MAX_NOTE_FILTER_ANCHORS {
            break;
        }
        anchors.extend(new.into_iter().map(str::to_string));
        paths.push(p.clone());
    }
    AskedNotes {
        paths,
        of: all.len(),
        notes: Vec::new(),
    }
}

/// `p` as a shell word: bare when it is only safe characters, otherwise in
/// single quotes, so the hint can be pasted whatever the file is called.
fn shell_word(p: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@%=".contains(c);
    if !p.is_empty() && p.chars().all(safe) && !p.starts_with('-') {
        p.to_string()
    } else {
        format!("'{}'", p.replace('\'', "'\\''"))
    }
}

/// The status line for the notes, naming the changed files they are on
/// (ours, not the notes' own text): `None` when there are none.
fn notes_line(asked: &AskedNotes) -> Option<String> {
    if asked.notes.is_empty() {
        return None;
    }
    let mut on: Vec<&str> = Vec::new();
    for n in &asked.notes {
        let anchor = n.untrusted.anchor.as_str();
        let hit = asked
            .paths
            .iter()
            .find(|p| p.as_str() == anchor || ancestors(p).contains(&anchor));
        if let Some(p) = hit {
            if !on.contains(&p.as_str()) {
                on.push(p);
            }
        }
    }
    on.sort_unstable();
    let count = plural(asked.notes.len(), "note");
    let files = if asked.paths.len() < asked.of {
        format!(
            "on the first {} of {} changed files",
            asked.paths.len(),
            asked.of
        )
    } else {
        "on changed files".to_string()
    };
    Some(match on.as_slice() {
        // A name the shell word could not show as it is has no command to paste.
        [one] if one_line(one) == **one => {
            format!("{count} {files}: leep note list {}", shell_word(one))
        }
        [] => format!("{count} {files}: leep note list PATH"),
        some => {
            let shown = some
                .iter()
                .take(3)
                .map(|p| one_line(p))
                .collect::<Vec<_>>()
                .join(", ");
            let more = match some.len().saturating_sub(3) {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            format!("{count} {files} ({shown}{more}): leep note list PATH")
        }
    })
}

#[derive(Serialize)]
struct Picking {
    from: String,
    operation: &'static str,
}

#[derive(Serialize)]
struct Bisecting {
    bad: Option<ChangesetId>,
    good: Vec<ChangesetId>,
    skip: Vec<ChangesetId>,
    original_base: ChangesetId,
    original_ref: String,
}

#[derive(Serialize)]
struct Entry {
    path: String,
    status: Change,
}

/// Where the base stands against the target ref. Counts are generation
/// differences, exact for a linear history.
enum Relation {
    OnTarget,
    /// The target's head is in the base's history.
    Ahead(u64),
    /// The base is in the target's history, below its head: the
    /// generations between, if the server said within [`behind_within`].
    Behind(Option<u64>),
    /// Each side has commits the other lacks.
    Diverged {
        ahead: u64,
        behind: u64,
    },
    /// No common ancestor at all.
    Unrelated,
}

/// A clean working copy with no base and no files is one whose first
/// checkout never ran, as an `init` or `clone` killed while downloading
/// leaves it. Say how to finish when the target ref has a head to check out;
/// offline, or with no such ref, say nothing.
fn nothing_checked_out(ctx: &Ctx, asking: &Asking) {
    let s = &ctx.wc.state;
    if s.base.is_some() || !s.files.is_empty() || s.materializing.is_some() {
        return;
    }
    let target = &ctx.wc.config.target_ref;
    if let Some(head) = asking
        .ask(ANY, |t| ctx.client.get_ref_once(target, t))
        .and_then(|r| r.target)
    {
        outln!(
            "nothing checked out yet: `leep sync` checks out {target} at {} \
             (an init or clone stopped before writing any file leaves this)",
            short(head)
        );
    }
}

/// Where the base stands, as far as the server could say: against the
/// target, against [`TRUNK`], and the branch's own commits. Best effort:
/// `status` must keep working offline, so any failure leaves a field `None`.
#[derive(Default)]
struct Counts {
    rel: Option<Relation>,
    /// Of the commits ahead, how many the trunk lacks too (generations).
    not_on_trunk: Option<u64>,
    own: Option<u64>,
    /// The target ref does not exist on the server.
    target_missing: bool,
    /// On a branch: commits `main` gained since the base left its history,
    /// as `Some(None)` when the server did not say how many in time.
    trunk_ahead: Option<Option<u64>>,
    /// On a branch: the trunk's head, when the server named it.
    trunk_head: Option<ChangesetId>,
}

/// The first log page `status` reads for [`own_commits`], and the most the
/// one more page may hold when the walk did not end in it. Agents run
/// `status` often, so the usual case stays one small page, and the second
/// is sized from the generations it must reach (`second_page`).
const OWN_FIRST_PAGE: usize = 32;
const OWN_SECOND_PAGE: usize = 1000;

/// How many entries the second page asks for to reach generation `low` from
/// a first page ending at `floor`: one per generation, plus a quarter and
/// 32 for the side branches that share them. `None` when even one per
/// generation is over [`OWN_SECOND_PAGE`]: that page could not end the
/// walk, so it is not asked for.
fn second_page(floor: u64, low: u64) -> Option<usize> {
    let gens = usize::try_from(floor.saturating_sub(low).checked_add(1)?).ok()?;
    (gens <= OWN_SECOND_PAGE).then(|| (gens + gens / 4 + 32).min(OWN_SECOND_PAGE))
}

/// How long all the server questions of one `status` may take together.
/// Past it, status prints what it knows and a line that the server did not
/// answer in time: it must keep working with a server that accepts and
/// never answers, as it does offline. 5 s, since a whole status against
/// the live server took up to 2.9 s from one agent's machine (2026-12-28),
/// and a normal answer must not be cut off. `LEEP_DEBUG_STATUS_WITHIN_MS`
/// sets it, in debug builds only, for tests.
fn status_within() -> Duration {
    const STATUS_WITHIN: Duration = Duration::from_secs(5);
    if cfg!(debug_assertions) {
        if let Some(ms) = std::env::var("LEEP_DEBUG_STATUS_WITHIN_MS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            return Duration::from_millis(ms);
        }
    }
    STATUS_WITHIN
}

/// Less than this left is no time for a question.
const LEAST_ASK: Duration = Duration::from_millis(20);

/// How long a busy answer (429, 503) is waited out at least before the
/// question is asked again: also when its `Retry-After` is shorter, or 0,
/// so that one status never asks a busy server as fast as it answers.
const BUSY_WAIT: Duration = Duration::from_millis(250);

/// A server that answered it is too busy for now (429, 503): asked again
/// when its time allows, otherwise not answered. A refused or failed
/// connection is not busy.
fn busy(e: &crate::error::CliError) -> bool {
    matches!(e.http_status(), Some(429 | 503))
}

/// Requests one status keeps in flight at most. Its questions go side by
/// side, but over HTTP/1.1 each is a connection of its own, and a server
/// near its connection cap feels every one.
const MAX_IN_FLIGHT: usize = 4;

/// What is left of a command's time for its server questions, whether one
/// of them ran out of it, and the requests in flight: at most
/// [`MAX_IN_FLIGHT`], and one at a time once the server said it is busy,
/// until it answers again.
pub(crate) struct Asking {
    until: Instant,
    late: AtomicBool,
    flight: Mutex<Flight>,
    turn: Condvar,
}

#[derive(Default)]
struct Flight {
    in_flight: usize,
    /// Set by a busy answer, to when its wait ends (now, for a wait past
    /// the limit); cleared by an answer once it has ended.
    busy_until: Option<Instant>,
}

/// One request's place in flight, given back when dropped.
pub(crate) struct Slot<'a>(&'a Asking);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.flight().in_flight -= 1;
        self.0.turn.notify_all();
    }
}

impl Asking {
    pub(crate) fn within(total: Duration) -> Self {
        Asking {
            until: Instant::now() + total,
            late: AtomicBool::new(false),
            flight: Mutex::default(),
            turn: Condvar::new(),
        }
    }

    fn flight(&self) -> MutexGuard<'_, Flight> {
        self.flight.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A place in flight, waited for while the limit allows: `None` when
    /// it ran out first. After a busy answer every question waits out its
    /// wait, one shared by all of them, and goes one at a time, so the
    /// questions together ask a busy server about as often as one would.
    pub(crate) fn slot(&self) -> Option<Slot<'_>> {
        let mut f = self.flight();
        loop {
            let now = Instant::now();
            if now + LEAST_ASK >= self.until {
                return None;
            }
            let waiting = f.busy_until.filter(|b| *b > now);
            let room = if f.busy_until.is_some() {
                1
            } else {
                MAX_IN_FLIGHT
            };
            if waiting.is_none() && f.in_flight < room {
                f.in_flight += 1;
                return Some(Slot(self));
            }
            let wake = waiting.map_or(self.until, |b| b.min(self.until));
            f = self
                .turn
                .wait_timeout(f, wake.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// The server said it is busy: every question waits until `end`, or
    /// longer if another busy answer said so, and they go one at a time.
    fn busy_until(&self, end: Instant) {
        let mut f = self.flight();
        f.busy_until = Some(f.busy_until.map_or(end, |b| b.max(end)));
        drop(f);
        self.turn.notify_all();
    }

    /// The server answered: no more waiting for it. An answer that comes
    /// while a wait still runs was asked for before the busy answer that
    /// set it, since no request starts during one, and so ends nothing.
    fn answered(&self) {
        let mut f = self.flight();
        if f.busy_until.is_some_and(|b| b <= Instant::now()) {
            f.busy_until = None;
            drop(f);
            self.turn.notify_all();
        }
    }

    /// `ask` sent with `cap`, or what is left if less. `None` when it
    /// failed, or when no time was left to ask. A question not asked, or
    /// one that failed as what was left of the limit ran out, makes the
    /// answer late; one that ran out its own `cap` does not, since what
    /// status does without it is what it did before the limit. A busy
    /// answer is asked again as `Retry-After` allows within the question's
    /// time; one that time does not allow makes the answer late too, since
    /// it was not answered. Its own `cap` counts from when it is first sent,
    /// not while it waits for a place in flight.
    fn ask<T>(&self, cap: Duration, ask: impl FnMut(Duration) -> Result<T>) -> Option<T> {
        self.try_ask(cap, ask)?.ok()
    }

    /// [`Asking::ask`] with the error kept.
    fn try_ask<T>(
        &self,
        cap: Duration,
        mut ask: impl FnMut(Duration) -> Result<T>,
    ) -> Option<Result<T>> {
        let mut own_until: Option<Instant> = None;
        let mut busy_answer = None;
        loop {
            let Some(_slot) = self.slot() else {
                self.mark_late();
                return busy_answer.map(Err);
            };
            let now = Instant::now();
            let own = *own_until.get_or_insert_with(|| now.checked_add(cap).unwrap_or(self.until));
            let by_limit = self.until <= own;
            let until = own.min(self.until);
            if now + LEAST_ASK >= until {
                if by_limit || busy_answer.is_some() {
                    self.mark_late();
                }
                return busy_answer.map(Err);
            }
            let e = match ask(until.saturating_duration_since(now)) {
                Ok(v) => {
                    self.answered();
                    return Some(Ok(v));
                }
                Err(e) => e,
            };
            if busy(&e) {
                let wait = e
                    .retry_after_ms()
                    .map_or(BUSY_WAIT, Duration::from_millis)
                    .max(BUSY_WAIT);
                let now = Instant::now();
                let end = now
                    .checked_add(wait)
                    .filter(|t| *t + LEAST_ASK < self.until);
                // A wait past the limit is one nobody can wait out: this
                // question gives up, and the others go on, one at a time.
                self.busy_until(end.unwrap_or(now));
                if end.is_some_and(|t| t + LEAST_ASK < until) {
                    busy_answer = Some(e);
                    continue;
                }
                self.mark_late();
            } else if by_limit && Instant::now() + LEAST_ASK >= until {
                self.mark_late();
            }
            return Some(Err(e));
        }
    }

    fn late(&self) -> bool {
        self.late.load(Ordering::Relaxed)
    }

    /// What is left of the time, `cap` at most.
    fn left(&self, cap: Duration) -> Duration {
        self.until
            .saturating_duration_since(Instant::now())
            .min(cap)
    }

    fn mark_late(&self) {
        self.late.store(true, Ordering::Relaxed);
    }
}

/// The newest commit a switch or checkout left behind for the target that
/// it does not hold, looked for in what is left of status's time
/// ([`super::branch::LEFT_WITHIN`] at most). A look that had something to
/// ask and found nothing as what was left of the limit ran out makes the
/// answer late. Its requests go one after another, so it takes one place
/// in flight for the whole look.
fn left_behind_here(ctx: &Ctx, asking: &Asking) -> Option<super::branch::LeftFor> {
    let (target, base) = (&ctx.wc.config.target_ref, ctx.wc.state.base);
    if super::branch::left_open(ctx, target, None, base).is_empty() {
        return None;
    }
    let Some(_slot) = asking.slot() else {
        asking.mark_late();
        return None;
    };
    let within = asking.left(super::branch::LEFT_WITHIN);
    let started = Instant::now();
    let found = super::branch::left_for_within(ctx, target, None, base, 1, within);
    let cut = within < super::branch::LEFT_WITHIN;
    if found.is_none() && cut && started.elapsed() + LEAST_ASK >= within {
        asking.mark_late();
    }
    found
}

/// The unsettled entries of the list of commits left behind, but the
/// base itself.
fn left_unchecked(ctx: &Ctx) -> Vec<leep_core::ChangesetId> {
    let base = ctx.wc.state.base;
    ctx.wc
        .state
        .left_behind
        .iter()
        .filter(|l| l.unsettled && Some(l.id) != base)
        .map(|l| l.id)
        .collect()
}

/// A scoped thread's result. Its panic goes on in this thread with the
/// same payload; the panic hook printed its message where it happened.
fn joined<T>(h: std::thread::ScopedJoinHandle<'_, T>) -> T {
    h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))
}

/// `LEEP_DEBUG_STATUS_PANIC=WHERE` panics in that thread of status, in
/// debug builds only, so tests see that a panic neither hangs status nor
/// loses its message.
fn debug_panic(at: &str) {
    if cfg!(debug_assertions) && std::env::var("LEEP_DEBUG_STATUS_PANIC").is_ok_and(|v| v == at) {
        panic!("status: a debug panic in the {at} question");
    }
}

/// No cap of a question's own: the command's limit alone.
const ANY: Duration = Duration::MAX;

/// How long [`behind_by`] waits. Past it, the line says behind without a
/// count: on a slow server the count costs a status on a base left behind
/// at most this, on top of the fork request before it.
/// `LEEP_DEBUG_BEHIND_WITHIN_MS` sets it, in debug builds only, for tests
/// on loaded runners.
fn behind_within() -> Duration {
    const BEHIND_WITHIN: Duration = Duration::from_millis(300);
    if cfg!(debug_assertions) {
        if let Some(ms) = std::env::var("LEEP_DEBUG_BEHIND_WITHIN_MS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            return Duration::from_millis(ms);
        }
    }
    BEHIND_WITHIN
}

/// How many generations `head` is above `base`, its ancestor: one log
/// entry of each, asked for at once, each sent once within
/// [`behind_within`].
fn behind_by(ctx: &Ctx, asking: &Asking, base: ChangesetId, head: ChangesetId) -> Option<u64> {
    let within = behind_within();
    let generation = |id: ChangesetId| {
        asking
            .ask(within, |t| ctx.client.log_summary_once(&id, 1, None, t))?
            .entries
            .first()
            .filter(|e| e.id == id)
            .map(|e| e.generation)
    };
    let (h, b) = std::thread::scope(|s| {
        let b = s.spawn(|| generation(base));
        (generation(head), b.join().ok().flatten())
    });
    Some(h?.saturating_sub(b?))
}

/// What `status` and `sync` say on a branch when `main` moved on since the
/// branch left it: `sync` follows the target ref, so it never brings that.
pub(crate) fn trunk_ahead_line(n: Option<u64>) -> String {
    let what = match n {
        Some(n) => format!(
            "{TRUNK} has {} this base lacks",
            plural(n as usize, "new commit")
        ),
        None => format!("{TRUNK} has new commits this base lacks"),
    };
    format!("{what}; `leep merge {TRUNK}` brings them in")
}

/// On a branch, how many commits `main` gained since `base` left it, as
/// [`Counts::trunk_ahead`] says; `None` on `main`, or when it is not known
/// or there are none. For `sync`, after it moved.
pub(crate) fn trunk_ahead(ctx: &Ctx, base: ChangesetId) -> Option<Option<u64>> {
    if ctx.wc.config.target_ref == TRUNK {
        return None;
    }
    let client = ctx.client.for_an_extra();
    let m = client.get_ref(TRUNK).ok()?.target?;
    let a = client.merge_base_counting(&base, &m).ok()?;
    trunk_ahead_of(ctx, &Asking::within(behind_within()), base, m, &a)
}

/// [`trunk_ahead`] from the merge base of `base` and the trunk's head `m`:
/// nothing when the trunk holds the base by a squash or has nothing new for
/// it. Said when the trunk holds the base directly (a new branch, or one
/// landed plainly): `leep merge` then moves it forward.
fn trunk_ahead_of(
    ctx: &Ctx,
    asking: &Asking,
    base: ChangesetId,
    m: ChangesetId,
    a: &leep_core::api::MergeBaseResponse,
) -> Option<Option<u64>> {
    let f = a.base?;
    if f == m || a.bases.contains(&base) {
        return None;
    }
    Some(behind_by(ctx, asking, f, m))
}

/// The head of `name` and the merge base of `base` with it, counting
/// squashes: `None` when either is not known, `Some((None, None))` when the
/// ref does not exist.
type Fork = (
    Option<ChangesetId>,
    Option<leep_core::api::MergeBaseResponse>,
);

fn fork_with(ctx: &Ctx, asking: &Asking, base: ChangesetId, name: &str) -> Option<Fork> {
    let head = asking
        .ask(ANY, |t| ctx.client.get_ref_once(name, t))?
        .target;
    let Some(h) = head else {
        return Some((None, None));
    };
    let m = asking.ask(ANY, |t| ctx.client.merge_base_once(&base, &h, true, t))?;
    Some((Some(h), Some(m)))
}

fn counts(ctx: &Ctx, asking: &Asking, base: ChangesetId) -> Counts {
    let mut out = Counts::default();
    let target = ctx.wc.config.target_ref.as_str();
    let trunk = target != TRUNK;
    // The target's head and fork, and on a branch the trunk's, side by
    // side: each is two requests, the second needing the first.
    let (fork, trunk_fork_answer) = std::thread::scope(|s| {
        let on_trunk = trunk.then(|| s.spawn(|| fork_with(ctx, asking, base, TRUNK)));
        let fork = fork_with(ctx, asking, base, target);
        (fork, on_trunk.map(joined))
    });
    let Some((head, target_answer)) = fork else {
        return out;
    };
    // `None`: no target; `Some(None)`: no common history. With squashes
    // counted (ADR 0129) the server also names every best common ancestor:
    // a second one of a criss-cross, or the branch commit a squash on the
    // target holds. All of them hold commits; an older server names none.
    let mut held: Vec<ChangesetId> = Vec::new();
    let target_fork = match target_answer {
        Some(m) => {
            held.extend(m.base.iter().chain(&m.bases));
            Some(m.base)
        }
        None => {
            out.target_missing = true;
            None
        }
    };
    // On a branch, the merge base with the trunk says whether the trunk
    // moved on since. `None`: unknown; `Some(None)`: no common history with
    // the trunk.
    let trunk_answer = trunk_fork_answer
        .flatten()
        .and_then(|(m, a)| Some((m?, a?)));
    if let Some((m, a)) = &trunk_answer {
        out.trunk_ahead = trunk_ahead_of(ctx, asking, base, *m, a);
        out.trunk_head = Some(*m);
    }
    // The walk must get down to one of these; the trunk's may lie lower.
    let target_held = held.clone();
    match (target_fork, head) {
        (Some(Some(f)), Some(h)) if f == base && h != base => {
            out.rel = Some(Relation::Behind(behind_by(ctx, asking, base, h)));
            return out;
        }
        (Some(Some(f)), _) if f == base => {
            out.rel = Some(Relation::OnTarget);
            return out;
        }
        (Some(None), _) => {
            out.rel = Some(Relation::Unrelated);
            return out;
        }
        _ => {}
    }
    // `None`: unknown; `Some(None)`: no common history with the trunk.
    let trunk_fork = if trunk {
        trunk_answer.map(|(_, m)| {
            held.extend(m.base.iter().chain(&m.bases));
            m.base
        })
    } else {
        target_fork
    };
    // One small page of the base's log, once and briefly: it gives the
    // generations below as well as the ancestry for the own count.
    let first = asking.ask(NOTES_WITHIN, |t| {
        ctx.client.log_summary_once(&base, OWN_FIRST_PAGE, None, t)
    });
    let mut next = None;
    let mut history = first.map(|p| {
        let complete = p.entries.len() < OWN_FIRST_PAGE;
        next = if complete { None } else { Some(p.next) };
        own_commits::History::new(p.entries, complete)
    });
    // The own count first, so a second page also serves the generations.
    // It needs every ref that may hold a commit: the target (unless it does
    // not exist) and, on a branch, the trunk.
    let can_count = if trunk {
        trunk_fork.is_some()
    } else {
        !out.target_missing
    };
    // Generations the pages lack, asked for once each.
    let asked: RefCell<HashMap<ChangesetId, Option<u64>>> = RefCell::default();
    let gen = |h: &Option<own_commits::History>, id: ChangesetId| {
        h.as_ref().and_then(|h| h.generation(id)).or_else(|| {
            *asked.borrow_mut().entry(id).or_insert_with(|| {
                asking
                    .ask(ANY, |t| ctx.client.get_changeset_once(&id, t))
                    .map(|c| c.generation)
            })
        })
    };
    if let (true, Some(h)) = (can_count, history.as_mut()) {
        out.own = own_commits::own_commits(base, &held, h);
    }
    if let (true, None, Some(floor)) = (
        can_count,
        out.own,
        history.as_ref().map(own_commits::History::floor),
    ) {
        // One more page, sized to reach the lowest merge base with the
        // target (with the trunk when there is no target), or none at all.
        let goal = if target_held.is_empty() {
            &held
        } else {
            &target_held
        };
        let low = goal.iter().map(|c| gen(&history, *c)).min().flatten();
        let size = low.and_then(|low| second_page(floor, low));
        let h = history.as_mut().expect("can_count with a page");
        // From the cursor, or from the start for a server without cursors.
        let more = size.and_then(|size| match next.flatten() {
            Some(after) => asking
                .ask(NOTES_WITHIN, |t| {
                    ctx.client.log_summary_once(&base, size, Some(&after), t)
                })
                .map(|p| (p, size, false)),
            None => asking
                .ask(NOTES_WITHIN, |t| {
                    ctx.client
                        .log_summary_once(&base, OWN_FIRST_PAGE + size, None, t)
                })
                .map(|p| (p, OWN_FIRST_PAGE + size, true)),
        });
        if let Some((p, limit, fresh)) = more {
            let complete = p.entries.len() < limit;
            if fresh {
                *h = own_commits::History::new(p.entries, complete);
            } else {
                h.add(p.entries, complete);
            }
            out.own = own_commits::own_commits(base, &held, h);
        }
    }

    // As before: generation differences from the merge bases.
    if let (Some(h), Some(Some(f))) = (head, target_fork) {
        out.rel = (|| {
            let low = gen(&history, f)?;
            let ahead = gen(&history, base)?.saturating_sub(low);
            if f == h {
                return Some(Relation::Ahead(ahead));
            }
            let behind = gen(&history, h)?.saturating_sub(low);
            Some(Relation::Diverged { ahead, behind })
        })();
    }
    let ahead = match out.rel {
        Some(Relation::Ahead(n) | Relation::Diverged { ahead: n, .. }) => Some(n),
        _ => None,
    };
    if trunk {
        out.not_on_trunk = ahead.and_then(|ahead| {
            let own = match trunk_fork? {
                Some(f) if f == base => 0,
                Some(f) => gen(&history, base)?.saturating_sub(gen(&history, f)?),
                None => ahead,
            };
            // A merge of the trunk also counts what the target already has.
            Some(own.min(ahead))
        });
    }

    out
}

/// The review refs that change files the target review ref changes
/// (ADR 0140), and whether the server is still comparing some. Asked only
/// on a review ref, and only of a server that named the feature in an
/// answer this command already had, so `status` sends nothing more
/// offline, to an older server, or on any other ref. Asked once, within
/// [`NOTES_WITHIN`] like the notes: a failure or a slow server is "not
/// known" (`None`), never a wait.
fn review_overlaps(ctx: &Ctx, asking: &Asking) -> Option<ReviewOverlapsResponse> {
    let target = &ctx.wc.config.target_ref;
    if !target.starts_with("review/") {
        return None;
    }
    let seen = crate::skew::seen()?;
    if !seen.features.iter().any(|f| f == FEATURE_REVIEW_OVERLAPS) {
        return None;
    }
    asking.ask(NOTES_WITHIN, |t| ctx.client.review_overlaps_once(target, t))
}

/// The ref finished work lands on, as everywhere else in the CLI.
pub(crate) const TRUNK: &str = "main";

/// Renames among the working copy's deleted and added files. A server that
/// refused a moment ago is not asked for each deleted file's contents; the
/// cached ones still count.
pub fn renames(ctx: &Ctx, st: &Status) -> Vec<RenameEntry> {
    working_renames(&ctx.wc, st, RenameOptions::default(), |h| {
        if ctx.client.refused_lately() {
            ctx.cache.get(h)
        } else {
            ctx.cache.fetch(&ctx.client, h).ok()
        }
    })
    .renames
}

/// [`renames`] with the server's blobs asked for within `asking`'s time,
/// and the exact renames alone when one cannot be read
/// ([`working_renames_whole`]). The limit and a busy server make status
/// late as for any question; a server that is down or refuses does not.
fn renames_within(ctx: &Ctx, asking: &Asking, st: &Status) -> Vec<RenameEntry> {
    working_renames_whole(&ctx.wc, st, RenameOptions::default(), |h| {
        if let Some(d) = ctx.cache.get(h) {
            return Some(d);
        }
        if ctx.client.refused_lately() {
            return None;
        }
        let data = asking.ask(ANY, |t| ctx.client.get_blob_once(h, t))?;
        // Taken only if it hashes to its name, as `Cache::fetch` does.
        ctx.cache.keep(h, &data).ok()?;
        Some(data)
    })
    .renames
}

pub fn run(ctx: &Ctx) -> Result<i32> {
    // A command cut off part-way is said above the changes, not instead of
    // them: what is on disk is the first thing to look at then.
    let cut_off = ctx.refuse_interrupted().err().map(|e| CutOff {
        message: e.message().to_string(),
        hint: e.hint().map(str::to_string),
        note: CUT_OFF_NOTE,
    });
    // The session's notices (ADR 0096), shown on stderr after the command;
    // best effort, like `relation`: status works offline.
    let st = status(&ctx.wc)?;
    let bisect = crate::bisect::BisectState::load(&ctx.wc.root)?;
    let marked = crate::private::marked_root(&ctx.wc.root);
    let private = marked.as_deref().and_then(crate::private::Private::load);
    // Asks the server only when something was left behind for the target,
    // and not while a merge, pick, restack, land resolution or bisect is
    // open: `leep merge` would refuse then.
    let busy = bisect.is_some() || ctx.refuse_in_progress().is_err();
    // All the server questions below share one limit, and go side by side
    // (at most [`MAX_IN_FLIGHT`] requests at once). Each answer is kept
    // apart and the output made from all of them once they are in, so it
    // is the same whatever order they come in.
    let asking = Asking::within(status_within());
    let (counts, renames, notes) = std::thread::scope(|s| {
        let notices = ctx.client.session().is_some().then(|| {
            s.spawn(|| {
                let _ = asking.ask(NOTICE_TIMEOUT, |t| ctx.client.notices_within(t));
            })
        });
        let renames = s.spawn(|| renames_within(ctx, &asking, &st));
        let notes = s.spawn(|| {
            debug_panic("notes");
            changed_notes(ctx, &asking, &st, marked.is_some())
        });
        let counts = ctx
            .wc
            .state
            .base
            .map(|b| counts(ctx, &asking, b))
            .unwrap_or_default();
        notices.map(joined);
        (counts, joined(renames), joined(notes))
    });
    // These read what the answers above said of the server (its features),
    // as they did when they were asked after them.
    let (overlaps, outside, left_here) = std::thread::scope(|s| {
        let overlaps = s.spawn(|| review_overlaps(ctx, &asking));
        let left_here = s.spawn(|| (!busy).then(|| left_behind_here(ctx, &asking)).flatten());
        let outside = untracked_outside_within(
            ctx,
            Some(&asking),
            if ctx.json { OUTSIDE_JSON } else { OUTSIDE_TEXT },
        );
        (joined(overlaps), outside, joined(left_here))
    });
    let outside = (!outside.is_empty()).then_some(outside);
    let Counts {
        rel,
        not_on_trunk: own,
        own: ahead_own,
        target_missing,
        trunk_ahead,
        trunk_head,
    } = counts;
    let ahead = match rel {
        Some(Relation::Ahead(n) | Relation::Diverged { ahead: n, .. }) => Some(n),
        _ => None,
    };
    let stashes = ctx.wc.state.stashes.len();
    if ctx.json {
        print_json(&Report {
            base: ctx.wc.state.base.map(|b| b.to_string()),
            target_ref: ctx.wc.config.target_ref.clone(),
            cut_off: cut_off.clone(),
            changes: st
                .entries
                .iter()
                .map(|e| Entry {
                    path: e.path.clone(),
                    status: e.change,
                })
                .collect(),
            not_utf8: &st.not_utf8,
            unreadable_files: &st.unreadable_files,
            unreadable_folders: &st.unreadable_folders,
            stashes,
            merging: ctx
                .wc
                .state
                .merge_in_progress
                .as_ref()
                .map(|m| m.other.to_string()),
            picking: ctx.wc.state.pick_in_progress.as_ref().map(|p| Picking {
                from: p.from.to_string(),
                operation: if p.revert { "revert" } else { "cherry-pick" },
            }),
            kept_aside: ctx.wc.state.kept_aside(),
            resolving: ctx.wc.state.resolving.as_ref(),
            outside: open_outside(&ctx.wc.state),
            restacking: ctx.wc.state.restack.as_ref(),
            bisecting: bisect.map(|b| Bisecting {
                bad: b.bad,
                good: b.good,
                skip: b.skip,
                original_base: b.original_base,
                original_ref: b.original_ref,
            }),
            private: private.clone(),
            on_target: rel
                .as_ref()
                .map(|r| matches!(r, Relation::OnTarget | Relation::Behind(_))),
            ahead,
            ahead_not_on_main: own,
            ahead_own,
            behind: match rel {
                Some(Relation::Diverged { behind, .. } | Relation::Behind(Some(behind))) => {
                    Some(behind)
                }
                _ => None,
            },
            main_ahead: trunk_ahead.flatten(),
            renames,
            notes: notes.notes.iter().map(StatusNote::from).collect(),
            review_overlaps_pending: overlaps.as_ref().is_some_and(|o| o.pending),
            review_overlaps: overlaps.map(|o| o.notices),
            untracked_outside: outside,
            left_behind: left_here,
            left_unchecked: left_unchecked(ctx),
            server_late: asking.late(),
        })?;
        return Ok(0);
    }
    let target = &ctx.wc.config.target_ref;
    if let (Some(p), Some(r)) = (&private, &marked) {
        outln!("{}", one_line(&crate::private::status_line(p, r)));
    }
    match ctx.wc.state.base {
        Some(b) => outln!("base {} (target {target})", short(b)),
        None => outln!("no base yet (target {target})"),
    }
    if let Some(c) = &cut_off {
        outln!("note: {}", c.message);
        if let Some(h) = &c.hint {
            outln!("hint: {h}");
        }
        outln!("note: {}", c.note);
    }
    // The exact own count when known; else, as before, the generations.
    let of_those = match (ahead_own, own, ahead) {
        (Some(0), Some(0), _) => format!(" (all on {TRUNK})"),
        (Some(0), _, _) => " (none of its own)".to_string(),
        (Some(o), _, Some(n)) if o < n => format!(" ({o} of its own)"),
        (Some(_), _, _) => String::new(),
        (None, Some(0), _) => format!(" (all on {TRUNK})"),
        (None, Some(own), Some(n)) if own < n => format!(" ({own} not on {TRUNK})"),
        _ => String::new(),
    };
    if let (true, Some(o)) = (target_missing, ahead_own) {
        outln!(
            "{target} is not on the server yet; base has {} of its own",
            plural(o as usize, "commit")
        );
    }
    match rel {
        Some(Relation::Ahead(n)) => outln!(
            "base is {} ahead of {target}{of_those}",
            plural(n as usize, "commit")
        ),
        Some(Relation::Diverged { ahead, behind }) => outln!(
            "base is {} ahead{of_those}, {} behind {target}",
            plural(ahead as usize, "commit"),
            plural(behind as usize, "commit")
        ),
        Some(Relation::Behind(n)) => {
            let by = n.map_or(String::new(), |n| {
                format!("{} ", plural(n as usize, "commit"))
            });
            // Sync refuses while a merge, pick, revert, restack or bisect
            // is unfinished, so it is not advised then.
            if bisect.is_some() || ctx.refuse_in_progress().is_err() {
                outln!("base is {by}behind {target}")
            } else {
                outln!("base is {by}behind {target}; `leep sync` moves it to the head")
            }
        }
        Some(Relation::Unrelated) => outln!("base shares no history with {target}"),
        _ => {}
    }
    // A merge in progress of the trunk's head brings its commits in; while
    // any merge is open, another one waits for its commit.
    match (trunk_ahead, &ctx.wc.state.merge_in_progress) {
        (Some(_), Some(m)) if Some(m.other) == trunk_head => {}
        (Some(n), Some(_)) => outln!(
            "{} after `leep commit` ends the merge in progress",
            trunk_ahead_line(n)
        ),
        (Some(n), None) => outln!("{}", trunk_ahead_line(n)),
        (None, _) => {}
    }
    if let Some(l) = &left_here {
        outln!("{}", l.line(target, !st.entries.is_empty()));
    }
    let unchecked = left_unchecked(ctx);
    if !unchecked.is_empty() {
        let ids: Vec<String> = unchecked.iter().map(|id| short(*id)).collect();
        outln!(
            "note: left behind by a move and not yet checked against the refs: {}; \
             `leep branch --left` checks and lists {}",
            ids.join(", "),
            if ids.len() == 1 { "it" } else { "them" }
        );
    }
    let overlap_notices = overlaps.map(|o| o.notices).unwrap_or_default();
    for line in super::session::notice_lines(&overlap_notices) {
        outln!("{line}");
    }
    if let Some(m) = &ctx.wc.state.merge_in_progress {
        outln!(
            "merging {} (fix the conflicts, then `leep commit`; `leep merge --abort` cancels)",
            short(m.other)
        );
    }
    if let Some(r) = ctx.wc.state.restack.as_ref().filter(|r| r.publishing()) {
        outln!(
            "restacking {} as {}: every copy made, making {} did not finish (`leep restack \
             --continue` finishes it; `leep restack --abort` gives it up)",
            one_line(&r.branch),
            one_line(&r.name),
            one_line(&r.name)
        );
    } else if let Some(r) = &ctx.wc.state.restack {
        outln!(
            "restacking {} as {}: {} of {} copied (fix the conflicts, then `leep restack \
             --continue`; `leep restack --abort` gives it up)",
            one_line(&r.branch),
            one_line(&r.name),
            r.copied.len(),
            r.copied.len() + r.left.len()
        );
    } else if let Some(p) = &ctx.wc.state.pick_in_progress {
        let (what, ing) = if p.revert {
            ("revert", "reverting")
        } else {
            ("cherry-pick", "cherry-picking")
        };
        outln!(
            "{ing} {} (fix the conflicts, then `leep commit`; `leep {what} --abort` cancels)",
            short(p.from)
        );
    }
    let aside = ctx.wc.state.kept_aside();
    if let (false, Some(op)) = (aside.is_empty(), ctx.wc.state.stopped_op()) {
        outln!(
            "left out of the {op}: {}, uncommitted when it started; the commit that ends it \
             leaves them out",
            crate::materialize::list_paths_up_to(aside, 10)
        );
    }
    if let Some(r) = &ctx.wc.state.resolving {
        outln!(
            "resolving the land of {} onto {} ({})",
            r.from
                .iter()
                .map(|id| short(*id))
                .collect::<Vec<_>>()
                .join(", "),
            r.target_ref,
            if ctx.wc.state.base == Some(r.onto) {
                "commit the resolution, then `leep land`"
            } else {
                "`leep land` to finish"
            }
        );
    }
    for line in outside_lines(&ctx.wc.state) {
        outln!("{line}");
    }
    if let Some(b) = &bisect {
        outln!(
            "bisecting: {}, {} good, {} skipped (`leep bisect reset` returns to {} on {})",
            b.bad
                .map_or("no bad changeset yet".to_string(), |id| format!(
                    "bad {}",
                    short(id)
                )),
            b.good.len(),
            b.skip.len(),
            short(b.original_base),
            b.original_ref
        );
    }
    if stashes > 0 {
        outln!(
            "{stashes} {}",
            if stashes == 1 { "stash" } else { "stashes" }
        );
    }
    if st.is_clean()
        && st.not_utf8.is_empty()
        && st.unreadable_files.is_empty()
        && !st.unreadable_folders.is_empty()
    {
        // Not "clean": what is in those folders is not known.
        outln!("nothing to commit among the files leep could look at");
    } else if st.is_clean() && st.not_utf8.is_empty() && st.unreadable_files.is_empty() {
        outln!("nothing to commit, working copy clean");
        nothing_checked_out(ctx, &asking);
    } else if st.is_clean() {
        // Not clean: there are files, only none leep can store.
        outln!("nothing to commit");
    }
    if let Some(line) = crate::status::not_utf8_line(&st.not_utf8, "status") {
        eprintln!("{line}");
    }
    if !st.unreadable_files.is_empty() {
        eprintln!(
            "warning: {} untracked {} cannot be read; `leep commit` refuses until {} readable, \
             moved out or ignored",
            st.unreadable_files.len(),
            if st.unreadable_files.len() == 1 {
                "file"
            } else {
                "files"
            },
            if st.unreadable_files.len() == 1 {
                "it is"
            } else {
                "they are"
            },
        );
    }
    for line in change_lines(&st, &renames) {
        let note = match line.strip_prefix("C ") {
            Some(p) => match ctx.wc.state.unresolved.iter().find(|u| one_line(u) == p) {
                Some(u) => format!(
                    " ({})",
                    super::checkout::with_deleted_words(
                        ctx.wc.state.sides.get(u),
                        u,
                        super::checkout::into_works(
                            &ctx.wc,
                            ctx.wc.state.sides.get(u),
                            &[&ctx.wc.state.conflicts, &ctx.wc.state.unresolved],
                        ),
                        "no text merge: kept your version".to_string()
                    )
                ),
                None => String::new(),
            },
            None => String::new(),
        };
        outln!("{}{note}", paint_letter(&line));
    }
    for path in &st.unreadable_files {
        outln!("? {} (cannot be read)", one_line(path));
    }
    if let Some(o) = &outside {
        for line in outside_untracked_lines(o) {
            outln!("{line}");
        }
    }
    warn_old_temp_files(ctx, &st, "`leep commit` would record");
    if let Some(line) = notes_line(&notes) {
        outln!("{line}");
    }
    if st.has_conflicts() {
        outln!(
            "unresolved conflicts: fix the markers, or `leep resolve PATH` once you have \
             chosen, or take one side whole with `leep resolve --ours PATH` (the `<<<<<<<` \
             side) or `--theirs PATH` (the `>>>>>>>` side); `leep cat {} PATH` shows the other side",
            other_side(&ctx.wc.state)
        );
    }
    if asking.late() {
        outln!("{}", late_line(status_within()));
    }
    Ok(0)
}

/// The line that says what a late server leaves out.
fn late_line(within: Duration) -> String {
    let ms = within.as_millis();
    let within = match ms % 1000 {
        0 => format!("{} s", ms / 1000),
        _ => format!("{ms} ms"),
    };
    format!(
        "the server did not answer in time, or was busy ({within} for all of status's \
         questions): what it would add here is left out"
    )
}

/// The revision `leep cat` reads the other side of a conflict from. After
/// `sync`, `land` or `stash apply` the base is the other side; during a
/// merge it is the merged revision, during a cherry-pick the picked one, and
/// during a revert the reverted one's parent, whose text the revert brings
/// back. The base is your own side then.
fn other_side(state: &crate::state::State) -> String {
    if let Some(m) = &state.merge_in_progress {
        return short(m.other);
    }
    match &state.pick_in_progress {
        Some(p) if p.revert => format!("{}^", short(p.from)),
        Some(p) => short(p.from),
        None => "@".to_string(),
    }
}

/// New files named as a leep from before `.leep/tmp` named the temp file it
/// wrote beside a target, `.NAME.leep-tmp-PID`, next to a tracked `NAME`:
/// most likely left when that leep was killed while writing `NAME`. They
/// are only named, never skipped or deleted, because a user's own file
/// can look the same; nothing tells the two apart for certain.
pub fn old_temp_files(ctx: &Ctx, st: &Status) -> Vec<String> {
    st.entries
        .iter()
        .filter(|e| e.change == Change::Added)
        .filter(|e| {
            let (dir, name) = match e.path.rsplit_once('/') {
                Some((d, n)) => (Some(d), n),
                None => (None, e.path.as_str()),
            };
            let Some((target, pid)) = name
                .strip_prefix('.')
                .and_then(|n| n.rsplit_once(".leep-tmp-"))
            else {
                return false;
            };
            let tracked = match dir {
                Some(d) => format!("{d}/{target}"),
                None => target.to_string(),
            };
            !pid.is_empty()
                && pid.bytes().all(|b| b.is_ascii_digit())
                && ctx.wc.state.files.contains_key(&tracked)
        })
        .map(|e| one_line(&e.path))
        .collect()
}

/// Say on stderr which new files [`old_temp_files`] found, and that `what`.
pub fn warn_old_temp_files(ctx: &Ctx, st: &Status, what: &str) {
    let found = old_temp_files(ctx, st);
    if found.is_empty() {
        return;
    }
    let one = found.len() == 1;
    eprintln!(
        "warning: {} like {} an older leep left beside a tracked file when it was \
         killed while writing it; {what} {}. Delete {} unless {} yours: {}",
        if one {
            "this file looks"
        } else {
            "these files look"
        },
        if one { "a temp file" } else { "temp files" },
        if one { "it" } else { "them" },
        if one { "it" } else { "them" },
        if one { "it is" } else { "they are" },
        found.join(", ")
    );
}

/// One line per change; a detected rename takes the place of its delete and
/// add.
pub fn change_lines(st: &Status, renames: &[RenameEntry]) -> Vec<String> {
    let mut out = Vec::new();
    let moved_from: HashSet<&str> = renames.iter().map(|r| r.from.as_str()).collect();
    let moved_to: HashMap<&str, _> = renames.iter().map(|r| (r.to.as_str(), r)).collect();
    for e in &st.entries {
        match (e.change, moved_to.get(e.path.as_str())) {
            (Change::Deleted, _) if moved_from.contains(e.path.as_str()) => {}
            (Change::Added, Some(r)) => {
                let line = rename_line(r.from.as_str(), &e.path, r.similarity);
                out.push(one_line(&line));
            }
            _ => out.push(format!("{} {}", e.change.letter(), one_line(&e.path))),
        }
    }
    out
}

/// `X path` with the status letter coloured; other lines (renames) as is.
fn paint_letter(line: &str) -> String {
    let mut chars = line.chars();
    match (chars.next(), chars.next()) {
        (Some(c @ ('A' | 'M' | 'D' | 'C')), Some(' ')) => {
            format!("{}{}", crate::term::letter(c), &line[1..])
        }
        _ => line.to_string(),
    }
}

/// How many untracked files outside the prefixes status names, and with
/// `--json`.
const OUTSIDE_TEXT: usize = 10;
const OUTSIDE_JSON: usize = 100;

/// Where the ignore files from outside the prefixes are kept, by base.
const OUTSIDE_RULES: &str = "outside-ignore.json";
/// Largest ignore file read from the server.
const MAX_IGNORE_FILE: usize = 256 * 1024;
/// How long each of those reads may take.
const IGNORE_WITHIN: Duration = Duration::from_secs(2);

/// `.leep/outside-ignore.json`: a cache, read as absent when it is
/// missing, damaged or of another base (FORMATS.md).
#[derive(Serialize, serde::Deserialize)]
struct OutsideRules {
    base: ChangesetId,
    /// Each root ignore file as the base has it; `None` when it has none.
    files: std::collections::BTreeMap<String, Option<String>>,
}

fn rules_path(ctx: &Ctx) -> std::path::PathBuf {
    ctx.wc.root.join(crate::state::DIR).join(OUTSIDE_RULES)
}

fn kept_rules(ctx: &Ctx) -> Option<OutsideRules> {
    std::fs::read(rules_path(ctx))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// Best effort: a failed write leaves the next run to ask again.
fn keep_rules(ctx: &Ctx, rules: &OutsideRules) {
    if let Ok(bytes) = serde_json::to_vec(rules) {
        let _ = crate::state::atomic_write_cache(&rules_path(ctx), &bytes);
    }
}

/// The untracked files outside a sparse working copy's prefixes, at most
/// `list` entries named ([`crate::status::untracked_outside`]). A full
/// working copy reads nothing. A root ignore file outside the prefixes is
/// read from the server at the base, briefly and only when the walk meets
/// something outside, and kept in `.leep` for that base; one that cannot be
/// read is left out and said.
pub(crate) fn untracked_outside(ctx: &Ctx, list: usize) -> Outside {
    untracked_outside_within(ctx, None, list)
}

/// [`untracked_outside`], with the ignore files read within `asking`'s
/// time when given.
fn untracked_outside_within(ctx: &Ctx, asking: Option<&Asking>, list: usize) -> Outside {
    use crate::status::Fetched;
    if ctx.wc.config.prefixes.is_empty() {
        return Outside::default();
    }
    let base = ctx.wc.state.base;
    let mut kept = kept_rules(ctx).filter(|r| Some(r.base) == base);
    let mut fetched = Vec::new();
    let out = crate::status::untracked_outside(
        &ctx.wc,
        &mut |name| {
            if let Some(v) = kept.as_ref().and_then(|k| k.files.get(name)) {
                return v
                    .clone()
                    .map_or(Fetched::Missing, |t| Fetched::Text(t.into_bytes()));
            }
            let Some(base) = base else {
                return Fetched::Missing;
            };
            let read = |t| ctx.client.file_quick(&base, name, MAX_IGNORE_FILE, Some(t));
            let read = match asking {
                Some(a) => a.try_ask(IGNORE_WITHIN, read),
                None => Some(read(IGNORE_WITHIN)),
            };
            let Some(read) = read else {
                return Fetched::Failed;
            };
            let got = match read {
                // A link's text is no rules.
                Ok(Some((_, Some(leep_core::FileKind::Symlink)))) | Ok(None) => {
                    return Fetched::NotRules
                }
                Ok(Some((bytes, _))) => Some(String::from_utf8_lossy(&bytes).into_owned()),
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                // Offline, slow or failing: not kept.
                Err(_) => return Fetched::Failed,
            };
            fetched.push((name.to_string(), got.clone()));
            got.map_or(Fetched::Missing, |t| Fetched::Text(t.into_bytes()))
        },
        list,
    );
    if let (false, Some(base)) = (fetched.is_empty(), base) {
        let k = kept.get_or_insert_with(|| OutsideRules {
            base,
            files: Default::default(),
        });
        k.files.extend(fetched);
        keep_rules(ctx, k);
    }
    out
}

/// After the commit `cs`, made as `id`: the kept ignore files hold for
/// `id` too when its one parent is their base and it changes neither of
/// them, so the next status asks nothing.
pub(crate) fn carry_outside_rules(ctx: &Ctx, cs: &leep_core::Changeset, id: ChangesetId) {
    let Some(mut k) = kept_rules(ctx) else { return };
    let touched = cs
        .changes
        .keys()
        .any(|p| crate::status::IGNORE_FILES.contains(&p.as_str()));
    if cs.parents == [k.base] && !touched {
        k.base = id;
        keep_rules(ctx, &k);
    }
}

/// The status lines for untracked files outside the prefixes.
pub(crate) fn outside_untracked_lines(o: &Outside) -> Vec<String> {
    let mut lines = vec![format!(
        "untracked outside this sparse checkout's prefixes, which `leep commit` leaves out \
         (`leep checkout @ --add-prefix PATH` takes them in{}):",
        if o.ignore_unread {
            "; the ignore rules there could not be read, so ignored files may show"
        } else {
            ""
        }
    )];
    lines.extend(
        o.paths
            .iter()
            .map(|p| format!("  {}", crate::fmt::quote_path("", p))),
    );
    if o.more || o.stopped {
        lines.push(format!(
            "  {}{} in all{}",
            if o.stopped { "at least " } else { "" },
            plural(o.count, "file"),
            if o.stopped {
                format!(" (stopped after {} entries)", crate::status::OUTSIDE_WALK)
            } else {
                format!(" (`leep --json status` lists up to {OUTSIDE_JSON})")
            }
        ));
    }
    lines
}

/// The outside changes of an open operation in a sparse working copy.
fn open_outside(
    state: &crate::state::State,
) -> Option<&std::collections::BTreeMap<String, String>> {
    state
        .sparse_open
        .as_ref()
        .filter(|_| state.open_op())
        .map(|o| &o.outside)
        .filter(|o| !o.is_empty())
}

/// What `status` and `diff` say about the changes an open operation
/// carries outside a sparse working copy's prefixes: they are part of it,
/// though not on disk.
pub(crate) fn outside_lines(state: &crate::state::State) -> Vec<String> {
    let Some(outside) = open_outside(state) else {
        return Vec::new();
    };
    let mut lines = vec![format!(
        "outside this sparse checkout, not on disk, and recorded by the commit that ends \
         it ({}):",
        crate::fmt::plural(outside.len(), "change")
    )];
    lines.extend(
        outside
            .iter()
            .map(|(p, l)| format!("  {l} {}", one_line(p))),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_second_page_is_sized_from_the_generations() {
        // A short way down: one per generation, a quarter and 32 more.
        assert_eq!(second_page(122, 2), Some(121 + 30 + 32));
        assert_eq!(second_page(10, 10), Some(1 + 32));
        // Capped once the margin would pass 1,000.
        assert_eq!(second_page(1000, 1), Some(1000));
        // Over 1,000 generations no page could reach: none is asked for.
        assert_eq!(second_page(1001, 1), None);
        assert_eq!(second_page(u64::MAX, 0), None);
    }
    use crate::state::{MergeState, PickState, State};

    /// After a merge `@` is your own side; the hint names what was merged.
    #[test]
    fn the_other_side_of_a_conflict_is_what_is_being_merged_in() {
        let id = ChangesetId(leep_core::Hash::of_blob(b"other"));
        assert_eq!(other_side(&State::default()), "@");
        let merging = State {
            merge_in_progress: Some(MergeState {
                other: id,
                message: String::new(),
                added: vec![],
                wrote: None,
                wrote_kinds: Default::default(),
                kept_aside: Vec::new(),
                resolved: Vec::new(),
            }),
            ..State::default()
        };
        assert_eq!(other_side(&merging), short(id));
        let pick = |revert| State {
            pick_in_progress: Some(PickState {
                from: id,
                message: String::new(),
                revert,
                added: vec![],
                wrote: None,
                wrote_kinds: Default::default(),
                kept_aside: Vec::new(),
                temp: None,
                resolved: Vec::new(),
            }),
            ..State::default()
        };
        assert_eq!(other_side(&pick(false)), short(id));
        assert_eq!(other_side(&pick(true)), format!("{}^", short(id)));
    }

    #[test]
    fn notes_paths_stay_under_both_caps() {
        let many: Vec<String> = (0..150).map(|i| format!("f{i:03}")).collect();
        let a = notes_paths(many.iter().map(String::as_str));
        assert_eq!((a.paths.len(), a.of), (MAX_NOTE_FILTER_PATHS, 150));
        assert_eq!(a.paths[0], "f000");

        // 40 files 60 directories deep, each in its own tree: 61 anchors
        // apiece, so 6 fit under 384.
        let deep: Vec<String> = (0..40)
            .map(|i| format!("{}/f", vec![format!("d{i}"); 60].join("/")))
            .collect();
        let a = notes_paths(deep.iter().map(String::as_str));
        assert_eq!((a.paths.len(), a.of), (6, 40));
        let filter = leep_core::coord::NoteFilter {
            paths: a.paths.clone(),
            ..Default::default()
        };
        assert!(filter.path_anchors().len() <= MAX_NOTE_FILTER_ANCHORS);
        filter.check().unwrap();
    }

    #[test]
    fn notes_paths_are_normalized_like_the_server() {
        let a = notes_paths([" a.rs", "a.rs", "./b/c/", ""].into_iter());
        assert_eq!(a.paths, ["a.rs", "b/c"]);
        assert_eq!(a.of, 2);
    }

    /// A conflicted file keeps its note whatever its name holds, and the
    /// notes hint offers no command that would not name the file.
    #[test]
    fn odd_names_stay_on_their_line() {
        let note = |anchor: &str| -> NoteEntry {
            serde_json::from_value(serde_json::json!({
                "id": 1, "kind": "k", "trust": "agent", "state": "open",
                "principal": "p", "anchor_type": "path", "created": 1,
                "untrusted": {"anchor": anchor, "title": "t", "body": ""},
            }))
            .unwrap()
        };
        let line = |p: &str| {
            notes_line(&AskedNotes {
                paths: vec![p.to_string()],
                of: 1,
                notes: vec![note(p)],
            })
            .unwrap()
        };
        assert_eq!(line("a b"), "1 note on changed files: leep note list 'a b'");
        assert_eq!(
            line("a\u{1b}b"),
            "1 note on changed files (a\\u{1b}b): leep note list PATH"
        );
    }

    #[test]
    fn shell_words_paste_safely() {
        assert_eq!(shell_word("src/a_b-1.rs"), "src/a_b-1.rs");
        assert_eq!(shell_word("my file.rs"), "'my file.rs'");
        assert_eq!(shell_word("$(rm -rf x)"), "'$(rm -rf x)'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        assert_eq!(shell_word("-x"), "'-x'");
    }
}
