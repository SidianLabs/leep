//! Blocking HTTP client wrapping every endpoint in `leep_core::api`.
//!
//! Every failed request becomes a [`CliError`] whose kind follows the HTTP
//! status (ADR 0034): no connection is `Unreachable`, 5xx `Server`, 408
//! `Timeout`, 429 `RateLimited`, 404 `NotFound`, 409 `Conflict` (retryable),
//! 401 and 403 `Auth`, any other 4xx `User`. `ErrorResponse` bodies become the
//! error message. 401 and 403 get fixed, token-free messages instead.
//!
//! A 429 from the server's request limits (ADR 0020) is retried for GET
//! requests only, honoring `Retry-After`; anything else fails at once, since a
//! blind retry of a write could repeat it. So is a 503 that carries
//! `Leep-Refused` (an expensive read refused before any work, ADR 0060).
//! Both waits get up to 50% random jitter so clients refused together, such
//! as the parallel downloads of one checkout, do not return together. A
//! stated `Retry-After` stays on the error (`retry_after_ms`) when it is
//! reported, so a caller that retries does not come back sooner. Of the
//! writes a land is sent again after such a 503 ([`Client::land_resending`]):
//! the header says it was not admitted, so even a land without a land id
//! may be resent. Any other request refused for the server's body budget, or
//! for its token's share of it (a 429, also with `Leep-Refused:
//! body-budget`), waits as long as a refused land does
//! ([`ADMISSION_WAIT`]), since a commit needs every one it sends. What only
//! adds to a finished command's output does not wait
//! ([`Client::for_an_extra`]).
//!
//! Index-backed queries (log, last-change, blame, search) send
//! `Leep-Indexing: retry` (ADR 0058): a server whose index lags answers 503
//! with `Retry-After`, which is retried, saying so on stderr, for up to
//! `LEEP_INDEX_WAIT` seconds (60) in all, then reported as `indexing`.
//! With `--stale-ok` they send `stale-ok` and take an answer at an older
//! changeset instead.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use leep_core::api::*;
use leep_core::check::PROMOTION_ONLY_MARKER;
use leep_core::refname::MISSING_REF_MARKER;
use leep_core::review::NEEDS_REVIEW_MARKER;
use leep_core::signature::NOT_SIGNED_MARKER;
use leep_core::{Changeset, ChangesetId, FileKind, Hash};
use reqwest::blocking::{Client as Http, RequestBuilder, Response};
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER,
};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;

use crate::error::{CliError, Delivery, ErrorKind, Result};
use crate::notices::NoticeFocus;

/// Tries per GET before a 429, or a 503 with `Leep-Refused`, is reported.
const MAX_ATTEMPTS: u32 = 4;
/// Times a land with a land id is sent again after an answer that may not
/// have been the server's last word (ADR 0057).
const LAND_RESENDS: u32 = 3;
/// The most time a land spends waiting to be sent again after the server
/// refused to admit it (503 with `Leep-Refused`, ADR 0060): a budget of its
/// own beside [`LAND_RESENDS`]. Time, not a count: a full queue answers
/// `Retry-After: 1`, and five tries of that gave up after six seconds while
/// clients that happened to send between batches kept landing. Many turns
/// long (ADR 0156): in a large herd a minute gave up on lands whose turn was
/// near.
const ADMISSION_WAIT: Duration = Duration::from_secs(300);
/// The shortest pause before a refused land is sent again, so a
/// `Retry-After: 0` does not turn the budget into a busy loop.
const ADMISSION_MIN_PAUSE: Duration = Duration::from_millis(100);

/// A body worth sparing ([`Client::body_went_out`]). A smaller one costs
/// less in all its tries than [`MAX_SENT_AGAIN`].
pub(crate) const LARGE_BODY: u64 = 4 << 20;
/// How much of one large body is sent again after refusals that came only
/// once it had gone out; one more try is always made.
const MAX_SENT_AGAIN: u64 = 2 << 30;
/// The longest pause before such a body goes again, and half as much more
/// with the jitter.
const MAX_BODY_PAUSE: Duration = Duration::from_secs(40);
/// Tries of a blob upload the server refused for being busy (503 with
/// `Retry-After`, its in-flight body budget spent), and the most time spent
/// waiting between them in all. The upload is content-addressed, so sending
/// it again cannot do anything twice.
const BLOB_BUSY_ATTEMPTS: u32 = 3;
const BLOB_BUSY_WAIT: Duration = Duration::from_secs(10);
/// Times an interactive read (`leep search`) is sent again after the
/// server refused it for being busy, each after [`Client::send`]'s own
/// tries, and the most time spent waiting between them.
const READ_RESENDS: u32 = 4;
const READ_WAIT: Duration = Duration::from_secs(30);
/// Times a request that is safe to repeat is sent again after its
/// connection was lost, and the first pause before that (it doubles).
const DROPPED_RESENDS: u32 = 2;
const DROPPED_PAUSE: Duration = Duration::from_millis(200);
/// Longest pause between tries. A longer `Retry-After` means the server wants
/// the caller gone for a while, so fail with that advice instead of hanging.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct Client {
    base: String,
    /// `base` as messages show it: userinfo and query values replaced
    /// (`leep_core::redact::url`), made once here so no message prints the
    /// raw URL.
    shown: String,
    http: Http,
    has_token: bool,
    /// Sent as `X-Request-Id` on every request; shared by clones, so
    /// [`Client::new_request_id`] renames all of them.
    request_id: Arc<Mutex<String>>,
    /// Index-backed queries accept an answer at an older changeset.
    stale_ok: bool,
    /// How long, and how many times, index-backed queries retry an
    /// indexing 503: `LEEP_INDEX_WAIT` and unlimited unless set.
    index_retry: Option<(Duration, u32)>,
    /// Whether a GET refused with `Leep-Refused` is retried here, sleeping
    /// between tries, or reported at once.
    refusal_retries: bool,
    /// Whether an upload refused for the body budget is the caller's to send
    /// again ([`Client::returning_refused_uploads`]).
    refused_uploads_return: bool,
    /// Whether a retried refusal is said on stderr (off unless the CLI
    /// turns it on, and never for `--json`), and whether a read's was said
    /// already this command; shared by clones, so a command says it once.
    busy_notes: bool,
    busy_noted: Arc<std::sync::atomic::AtomicBool>,
    /// When the last "still waiting" line was said, shared by clones, so
    /// requests in parallel say it once an interval between them.
    wait_said: Arc<Mutex<Option<std::time::Instant>>>,
    /// [`ADMISSION_WAIT`], shorter in tests.
    admission_wait: Duration,
    /// In unit tests, where set: the pauses before retries, recorded
    /// instead of slept, so a test of a wait or a budget does not depend on
    /// how fast the machine runs.
    #[cfg(test)]
    pauses: Option<Arc<Mutex<Vec<Duration>>>>,
    /// The agent session sent as `Leep-Session` on every request (ADR
    /// 0095), so the server hears from the session; shared by clones.
    session: Arc<Mutex<Option<String>>>,
    /// Overlap notices answers carried (ADR 0096), gathered until the
    /// command or tool call shows them; shared by clones.
    notices: Arc<Mutex<Vec<Notice>>>,
    /// What the command's notices are about, for the CLI to choose which
    /// to show; shared by clones.
    focus: Arc<Mutex<NoticeFocus>>,
    /// Whether `GET /v1/notices` was asked this command; shared by clones.
    notices_asked: Arc<std::sync::atomic::AtomicBool>,
    /// Sent as `Leep-Notices` when set: the lowest level wanted, or `off`.
    notice_level: Option<String>,
    /// Sends `Leep-Notice-Stops: all`: answers carry every notice that
    /// stops a land of the request's files, said before or not.
    notice_stops: bool,
    /// Sent as `Leep-Target-Ref` on changeset creates: the working copy's
    /// target ref.
    target_ref: Option<String>,
    /// Why [`EXTRA_HEADERS_ENV`] could not be used, if it could not: every
    /// request then fails with it as a user error instead of being sent
    /// without the headers the server's gateway needs.
    bad_extra_headers: Option<Arc<str>>,
    /// When a request last failed to connect, cleared by any answer;
    /// shared by clones. See [`Client::refused_lately`].
    refused_at: Arc<Mutex<Option<std::time::Instant>>>,
    /// Whether the server answered a request of this client or a clone: a
    /// connection it refuses later is then not a wrong address.
    answered: Arc<std::sync::atomic::AtomicBool>,
    /// Whether something in front of the server refuses `/v1/submit`;
    /// shared by clones.
    submit_path: Arc<Mutex<PathRefused>>,
    /// When every request of this client must be over ([`Client::until`]).
    until: Option<std::time::Instant>,
}

/// A path that something in front of the server answered with 404 or 405.
/// It is not tried for a while: that is how an operator turns it off at a
/// balancer (ADR 0150), and each try would cost the upload and a look for
/// what it did. Never for good, since the same answer comes from an outage
/// that passes: a minute, twice as long each time it is refused again up to
/// an hour, and all forgotten once the server answers there itself.
#[derive(Default)]
struct PathRefused {
    until: Option<std::time::Instant>,
    pause: Duration,
}

impl PathRefused {
    const FIRST: Duration = Duration::from_secs(60);
    const LONGEST: Duration = Duration::from_secs(60 * 60);

    fn holds(&self, now: std::time::Instant) -> bool {
        self.until.is_some_and(|t| now < t)
    }

    fn refused(&mut self, now: std::time::Instant) {
        // Requests at the same moment are one refusal.
        if !self.holds(now) {
            self.pause = (2 * self.pause).clamp(Self::FIRST, Self::LONGEST);
            self.until = Some(now + self.pause);
        }
    }

    fn answered(&mut self) {
        *self = Self::default();
    }
}

/// The environment variable a client sends as `Leep-Notices` (ADR 0096):
/// the lowest notice level wanted (`near`, `same_file`, ...) or `off`.
pub const NOTICE_LEVEL_ENV: &str = "LEEP_NOTICE_LEVEL";

/// The environment variable holding extra headers sent on every request,
/// one `Name: value` per line: for a server behind a gateway such as
/// Cloudflare Access, which wants a service token in headers of its own.
pub const EXTRA_HEADERS_ENV: &str = "LEEP_EXTRA_HEADERS";

/// Parse [`EXTRA_HEADERS_ENV`]: one `Name: value` per line, blank lines
/// skipped, a name given twice sent twice. Values are marked sensitive, and
/// errors name the line, never its text, so no value reaches a log.
pub fn parse_extra_headers(text: &str) -> Result<HeaderMap> {
    let mut out = HeaderMap::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let bad = |why: &str| {
            CliError::user(format!(
                "{EXTRA_HEADERS_ENV} line {}: {why}; expected `Name: value`",
                i + 1
            ))
        };
        let (name, value) = line.split_once(':').ok_or_else(|| bad("no `:`"))?;
        let name = HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|_| bad("not a valid header name"))?;
        let value = value.trim();
        if value.is_empty() {
            return Err(bad("empty value"));
        }
        let mut value =
            HeaderValue::from_str(value).map_err(|_| bad("not a valid header value"))?;
        value.set_sensitive(true);
        out.append(name, value);
    }
    Ok(out)
}

/// How long asking for notices alone may take: they are advisory, so a
/// slow server costs them, not the command.
pub const NOTICE_TIMEOUT: Duration = Duration::from_secs(3);

/// Most bytes [`Client::get_blob_once`] reads: what fits a quick read.
const MAX_BLOB_ONCE: u64 = 64 << 20;

/// How long after a refused connect the best-effort requests skip the
/// server instead of asking again.
const REFUSED_FOR: Duration = Duration::from_secs(30);

/// `wait` as `GET /v1/events` takes it: seconds, to the millisecond.
pub fn wait_param(wait: Duration) -> String {
    format!("{:.3}", wait.as_secs_f64())
}

/// The answer to [`Client::events`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventsRead {
    Page(EventsResponse),
    /// 410: the cursor is older than the events kept, or from another
    /// store.
    Expired(CursorExpiredResponse),
}

/// How long index-backed queries keep retrying an indexing 503, unless
/// `LEEP_INDEX_WAIT` (seconds) says otherwise.
const INDEX_WAIT: Duration = Duration::from_secs(60);

/// What is left of one index-backed read's wait for a lagging index
/// (`LEEP_INDEX_WAIT`, or [`Client::with_index_retries`]): shared by every
/// try of the read, so that one sent again after a cut answer does not
/// start the wait afresh.
struct IndexWait {
    started: std::time::Instant,
    limit: Duration,
    retries: u32,
}

fn index_wait() -> Duration {
    std::env::var("LEEP_INDEX_WAIT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(INDEX_WAIT, Duration::from_secs)
}

/// Parameters of `GET /v1/log/{id}`; `extra` entries are `key:value` or `key`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogQuery {
    pub path: Option<String>,
    pub limit: Option<u32>,
    pub author: Option<String>,
    pub extra: Vec<String>,
    /// Continue a file's history across renames (needs a file `path`).
    pub follow: bool,
    /// The previous page's `next` cursor.
    pub after: Option<String>,
}

impl LogQuery {
    /// Query-string pairs in request order; `extra` repeats.
    pub fn params(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(p) = &self.path {
            out.push(("path", p.clone()));
        }
        if let Some(n) = self.limit {
            out.push(("limit", n.to_string()));
        }
        if let Some(a) = &self.author {
            out.push(("author", a.clone()));
        }
        out.extend(self.extra.iter().map(|e| ("extra", e.clone())));
        if self.follow {
            out.push(("follow", "true".into()));
        }
        if let Some(a) = &self.after {
            out.push(("after", a.clone()));
        }
        out
    }

    /// [`LogQuery::params`] plus the entry shape: only [`Client::log`] and
    /// [`Client::log_summary`] choose it, so each always gets the shape it
    /// decodes.
    fn params_for(&self, summary: bool) -> Vec<(&'static str, String)> {
        let mut out = self.params();
        if summary {
            out.push(("fields", "summary".into()));
        }
        out
    }
}

/// A summary log as either shape decodes: servers from before
/// `fields=summary` ignore it and send full entries, which are projected.
#[derive(serde::Deserialize)]
struct AnyLog {
    entries: Vec<AnyEntry>,
    #[serde(default)]
    next: Option<String>,
    #[serde(default)]
    answered_at: Option<ChangesetId>,
    #[serde(default)]
    behind: Option<u64>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum AnyEntry {
    Summary(LogSummaryEntry),
    Full(ChangesetInfo),
}

impl From<AnyLog> for LogSummaryResponse {
    fn from(log: AnyLog) -> Self {
        LogSummaryResponse {
            entries: log
                .entries
                .into_iter()
                .map(|e| match e {
                    AnyEntry::Summary(s) => s,
                    AnyEntry::Full(f) => f.into(),
                })
                .collect(),
            next: log.next,
            answered_at: log.answered_at,
            behind: log.behind,
        }
    }
}

/// One log page: entries, `next`, `answered_at`, `behind`.
type LogPageParts<E> = (Vec<E>, Option<String>, Option<ChangesetId>, Option<u64>);

/// Up to `want` entries of the log of `head` that `q` asks for, from pages
/// that `fetch` reads, each continuing at the previous one's cursor. A
/// page that names the id `head` resolved to ([`RESOLVED_HEADER`]) has
/// later pages asked for by that id, which the cursor belongs to. Returns
/// that id too, if a page named it.
fn pages<E>(
    head: &str,
    q: &LogQuery,
    want: usize,
    fetch: impl Fn(&str, &LogQuery) -> Result<(LogPageParts<E>, Option<ChangesetId>)>,
) -> Result<(LogPageParts<E>, Option<ChangesetId>)> {
    let mut q = q.clone();
    let mut head = head.to_string();
    let mut resolved = None;
    let mut out: LogPageParts<E> = (Vec::new(), None, None, None);
    loop {
        let left = want - out.0.len();
        q.limit = Some(left.min(LOG_PAGE as usize) as u32);
        let ((entries, next, answered_at, behind), id) = fetch(&head, &q)?;
        if let Some(id) = id.filter(|_| resolved.is_none()) {
            resolved = Some(id);
            head = id.to_string();
        }
        out.0.extend(entries);
        out.1 = next;
        // Later pages continue the walk the first one pinned.
        if out.2.is_none() {
            out.2 = answered_at;
            out.3 = behind;
        }
        if out.0.len() >= want || out.1.is_none() {
            return Ok((out, resolved));
        }
        moved_on(q.after.as_deref(), out.1.as_deref())?;
        q.after = out.1.clone();
    }
}

/// A page's `next` must differ from the cursor that asked for it: one that
/// answered the same cursor again would be asked for ever. A page with no
/// entries and a new cursor is fine (a filtered walk that stopped at a work
/// limit answers that).
pub(crate) fn moved_on(asked: Option<&str>, next: Option<&str>) -> Result<()> {
    match next {
        Some(n) if asked == Some(n) => Err(CliError::server(format!(
            "the server answered the cursor it was asked with ({n}) as the next one; \
             stopped rather than ask again"
        ))),
        _ => Ok(()),
    }
}

/// Parameters of `GET /v1/search/{rev}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchQuery {
    pub query: String,
    pub regex: bool,
    pub ignore_case: bool,
    pub path: Option<String>,
    pub glob: Option<String>,
    pub limit: Option<u32>,
    /// The previous page's `next` cursor.
    pub after: Option<String>,
}

impl SearchQuery {
    /// Query-string pairs; flags are sent only when set.
    pub fn params(&self) -> Vec<(&'static str, String)> {
        let mut out = vec![("q", self.query.clone())];
        if self.regex {
            out.push(("regex", "true".into()));
        }
        if self.ignore_case {
            out.push(("i", "true".into()));
        }
        if let Some(p) = &self.path {
            out.push(("path", p.clone()));
        }
        if let Some(g) = &self.glob {
            out.push(("glob", g.clone()));
        }
        if let Some(n) = self.limit {
            out.push(("limit", n.to_string()));
        }
        if let Some(a) = &self.after {
            out.push(("after", a.clone()));
        }
        out
    }
}

/// Most log entries the server returns per request.
pub const LOG_PAGE: u32 = 10_000;

/// Most search matches the server returns per request.
pub const SEARCH_PAGE: u32 = 1000;

/// `limit` and `after` of a paged request, when set.
fn page_params(limit: Option<usize>, after: Option<&str>) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if let Some(l) = limit {
        out.push(("limit", l.to_string()));
    }
    if let Some(a) = after {
        out.push(("after", a.to_string()));
    }
    out
}

/// Every page of a paged list. `fetch` gets a `limit` and the previous
/// page's `next` and answers that page; `next_of` reads its cursor. A server
/// that predates paging sends everything and no `next`, so that is one
/// request. A page that would end at a path too long for a cursor
/// (`cursor_unrepresentable`) cannot be paged past, so the list is asked
/// for once more without `limit` and that whole answer is used instead.
fn all_pages<P>(
    mut fetch: impl FnMut(Option<usize>, Option<&str>) -> Result<P>,
    next_of: impl Fn(&P) -> Option<String>,
) -> Result<Vec<P>> {
    let mut pages = Vec::new();
    let mut after: Option<String> = None;
    loop {
        match fetch(Some(MAX_PATHS_LIMIT), after.as_deref()) {
            Ok(p) => {
                let next = next_of(&p);
                moved_on(after.as_deref(), next.as_deref())?;
                after = next;
                pages.push(p);
                if after.is_none() {
                    return Ok(pages);
                }
            }
            Err(e) if e.server_code() == Some(error_code::CURSOR_UNREPRESENTABLE) => {
                return Ok(vec![fetch(None, None)?]);
            }
            Err(e) => return Err(e),
        }
    }
}

fn add_stats(total: &mut SearchStats, page: &SearchStats) {
    total.files_considered += page.files_considered;
    total.dirs_pruned += page.dirs_pruned;
    total.files_pruned += page.files_pruned;
    total.files_scanned += page.files_scanned;
    total.files_skipped += page.files_skipped;
    total.bytes_scanned += page.bytes_scanned;
    total.blob_rows_derived += page.blob_rows_derived;
    total.tree_rows_derived += page.tree_rows_derived;
    total.indexed = page.indexed;
}

/// How [`Client::resolve_rev`] read a revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevVia {
    /// A full changeset id.
    Id,
    /// A ref or tag name.
    Ref,
    /// A short id.
    Prefix,
    /// A revision with `~N` / `^N` suffixes.
    Suffix,
}

/// Percent-encode a URL path, keeping `/` so ref names like `team/x` work.
fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Percent-encode one URL path segment: [`enc`] that also encodes `/`, for
/// a revision in `/v1/log/{rev}` or `/v1/changesets/{rev}` (ADR 0082).
fn enc_segment(s: &str) -> String {
    enc(s).replace('/', "%2F")
}

/// Whether `s` in a URL path holds a `.` or `..` segment (split at `/`
/// unless `one`). The URL parser takes those as moves, percent-encoded or
/// not (`%2e%2e` too), so the request would go to another path: another
/// ref, or no route at all, which answers as if a login were needed.
fn dot_segment(s: &str, one: bool) -> bool {
    let dot = |p: &str| p == "." || p == "..";
    if one {
        dot(s)
    } else {
        s.split('/').any(dot)
    }
}

/// What the server says of a revision it does not know, for one that
/// [`dot_segment`] keeps from being asked.
fn no_such_revision(rev: &str) -> CliError {
    CliError::not_found(format!("no such revision: {rev:?}"))
}

/// The server's answer for a ref that does not exist.
fn no_ref(name: &str) -> RefResponse {
    RefResponse {
        name: name.to_string(),
        target: None,
    }
}

/// [`no_such_revision`] for a ref.
fn no_such_ref(name: &str) -> CliError {
    CliError::not_found(format!("no such ref: {name:?}"))
}

/// The changeset a revision resolved to, if the server says
/// ([`RESOLVED_HEADER`]).
fn resolved_of(resp: &Response) -> Option<ChangesetId> {
    resp.headers()
        .get(RESOLVED_HEADER)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// How long an idle pooled connection is kept. Below the server's default
/// `--header-read-timeout` (30 s), which closes an HTTP/1.1 connection idle
/// that long, so a long-running client (leep-mcp, the git mirror) does not
/// send a request on a connection the server is closing. A server with every
/// slot in use may close them after five seconds: a request can meet that, and
/// what is not safe to repeat then fails (docs/OPERATIONS.md, "Connections").
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a request may take, unless it sets its own. The blocking client
/// has no limit on the time between bytes, only on the whole request, so a
/// read whose answer can be large keeps this one: a slow link still
/// receiving must not be cut off.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a download ([`Client::download`]) waits for its answer to
/// start: a cold server may take a while to put a large batch together,
/// and dropping it starts that work again from zero.
pub const DOWNLOAD_HEADERS_LIMIT: Duration = Duration::from_secs(60);
/// How long a download waits for each next piece of its answer once it
/// started: past this the connection has stopped sending. A slow link
/// that still receives never meets it.
pub const DOWNLOAD_STALL_LIMIT: Duration = Duration::from_secs(30);
/// The whole-request limit of a download: not the way a stall is found
/// (that is [`DOWNLOAD_STALL_LIMIT`]), only the end of a helper thread a
/// dropped try left waiting on a connection that never closes.
const DOWNLOAD_REQUEST_LIMIT: Duration = Duration::from_secs(3600);
/// Bytes a download reads at a time.
const DOWNLOAD_PIECE: usize = 64 * 1024;
/// Pieces a download's channel holds: a slow disk holds the download
/// back at 512 KiB a download instead of filling memory.
const DOWNLOAD_QUEUE: usize = 8;
/// Helper threads of dropped tries still waiting on their connections.
const MAX_LEFT_BEHIND: usize = 64;
static LEFT_BEHIND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// TCP keepalive on every connection: a peer gone without a word is found
/// in minutes, which ends a helper thread left waiting on it.
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// One message from a download's helper thread.
enum Piece {
    Started,
    Bytes(Vec<u8>),
    End,
    Failed(CliError),
}

const RUNNING: u8 = 0;
const FINISHED: u8 = 1;
const DROPPED: u8 = 2;

type Counter = &'static std::sync::atomic::AtomicUsize;

/// The waiting side's hold on a helper: dropped before the helper
/// finished, the helper counts in `Counter` as left behind until it does.
struct Helper(Arc<std::sync::atomic::AtomicU8>, Counter);

impl Helper {
    fn finish(&self) {
        self.0.store(FINISHED, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::SeqCst;
        // Counted before the state says so, and taken back if the helper
        // had ended: [`Finished`] only takes back what was counted.
        self.1.fetch_add(1, SeqCst);
        if self
            .0
            .compare_exchange(RUNNING, DROPPED, SeqCst, SeqCst)
            .is_err()
        {
            self.1.fetch_sub(1, SeqCst);
        }
    }
}

/// The helper's side: at its end, it is no longer left behind.
struct Finished(Arc<std::sync::atomic::AtomicU8>, Counter);

impl Drop for Finished {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::SeqCst;
        if self
            .0
            .compare_exchange(RUNNING, FINISHED, SeqCst, SeqCst)
            .is_err()
            && self.0.load(SeqCst) == DROPPED
        {
            self.1.fetch_sub(1, SeqCst);
        }
    }
}

/// Helper threads of dropped downloads still running, for tests.
pub fn downloads_left_behind() -> usize {
    LEFT_BEHIND.load(std::sync::atomic::Ordering::SeqCst)
}

/// [`DOWNLOAD_HEADERS_LIMIT`] and [`DOWNLOAD_STALL_LIMIT`]; a debug build
/// takes the second from `LEEP_DEBUG_DOWNLOAD_STALL_MS`, and twice it for
/// the first, so tests need not wait half a minute.
fn download_limits() -> (Duration, Duration) {
    let debug = cfg!(debug_assertions)
        .then(|| std::env::var("LEEP_DEBUG_DOWNLOAD_STALL_MS").ok())
        .flatten()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis);
    match debug {
        Some(d) => (d * 2, d),
        None => (DOWNLOAD_HEADERS_LIMIT, DOWNLOAD_STALL_LIMIT),
    }
}

/// A read of a download's body that failed.
fn read_failed(what: &str, e: &std::io::Error) -> CliError {
    let timeout = e.kind() == std::io::ErrorKind::TimedOut
        || e.get_ref()
            .and_then(|i| i.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout);
    let kind = if timeout {
        ErrorKind::Timeout
    } else {
        ErrorKind::Server
    };
    CliError::new(
        kind,
        format!(
            "download of {what} failed: {}",
            leep_core::redact::text(&e.to_string())
        ),
    )
    .retryable(true)
}

/// How long a connection may take to open: a server that does not take it
/// in this long is down or unreachable, and waiting longer only hides that.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a small read ([`small_read`]) may take: its answer is a few
/// kilobytes, so past this the server is stuck, not busy sending.
const SMALL_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// The most log entries a page may ask for and still be a small read.
const SMALL_LOG_PAGE: u32 = 1000;

fn http_builder() -> reqwest::blocking::ClientBuilder {
    Http::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .tcp_keepalive(TCP_KEEPALIVE)
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .redirect(crate::redirect::same_address_only())
}

impl Client {
    pub fn new(server: &str) -> Self {
        Self::with_token(server, None)
    }

    /// Send `Authorization: Bearer <token>` on every request. The header is
    /// marked sensitive so it is redacted from debug output.
    ///
    /// Also sends the headers [`EXTRA_HEADERS_ENV`] names; if it cannot be
    /// parsed, every request fails with a user error saying which line.
    pub fn with_token(server: &str, token: Option<&str>) -> Self {
        Self::with_headers(
            server,
            token,
            std::env::var(EXTRA_HEADERS_ENV).ok().as_deref(),
        )
    }

    /// A client sending `token` and the extra headers `extra` (the text of
    /// [`EXTRA_HEADERS_ENV`]) and nothing else: the CLI decides for each
    /// server what goes ([`crate::credentials`]).
    pub fn with_credentials(server: &str, token: Option<&str>, extra: Option<&str>) -> Self {
        Self::with_headers(server, token, extra)
    }

    /// [`Client::with_token`] with `extra` in place of [`EXTRA_HEADERS_ENV`].
    fn with_headers(server: &str, token: Option<&str>, extra: Option<&str>) -> Self {
        let mut builder = http_builder();
        let (mut h, bad_extra_headers) = match extra.map(parse_extra_headers) {
            None => (HeaderMap::new(), None),
            Some(Ok(h)) => (h, None),
            Some(Err(e)) => (HeaderMap::new(), Some(Arc::from(e.to_string()))),
        };
        if let Some(t) = token {
            if let Ok(mut v) = HeaderValue::from_str(&format!("Bearer {t}")) {
                v.set_sensitive(true);
                h.insert(AUTHORIZATION, v);
            }
        }
        if !h.is_empty() {
            builder = builder.default_headers(h);
        }
        Client {
            bad_extra_headers,
            base: server.trim_end_matches('/').to_string(),
            shown: leep_core::redact::url(server.trim_end_matches('/')),
            http: builder.build().expect("http client builds"),
            has_token: token.is_some(),
            request_id: Arc::new(Mutex::new(invocation_request_id().to_string())),
            stale_ok: false,
            index_retry: None,
            refusal_retries: true,
            refused_uploads_return: false,
            busy_notes: false,
            busy_noted: Arc::default(),
            wait_said: Arc::default(),
            admission_wait: ADMISSION_WAIT,
            #[cfg(test)]
            pauses: None,
            session: Arc::default(),
            notices: Arc::default(),
            focus: Arc::default(),
            notices_asked: Arc::default(),
            refused_at: Arc::default(),
            answered: Arc::default(),
            submit_path: Arc::default(),
            until: None,
            notice_stops: false,
            notice_level: std::env::var(NOTICE_LEVEL_ENV)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty() && HeaderValue::from_str(v).is_ok()),
            target_ref: None,
        }
    }

    /// Name `target` as where this client's changesets are meant to land
    /// (`Leep-Target-Ref` on creates).
    pub fn with_target_ref(mut self, target: Option<&str>) -> Self {
        self.target_ref = target.map(str::to_string);
        self
    }

    /// Send `Leep-Session: KEY` on every request from now on, in this
    /// client and its clones (`None` stops): each request is then a
    /// heartbeat of the caller's session of that key (ADR 0095). A key a
    /// header cannot carry is not sent.
    pub fn set_session(&self, key: Option<&str>) {
        let key = key
            .map(str::trim)
            .filter(|k| !k.is_empty() && HeaderValue::from_str(k).is_ok());
        *self.session.lock().unwrap() = key.map(str::to_string);
    }

    /// [`Client::set_session`] as a builder.
    pub fn with_session(self, key: Option<&str>) -> Self {
        self.set_session(key);
        self
    }

    /// The key sent as `Leep-Session`, if any.
    pub fn session(&self) -> Option<String> {
        self.session.lock().unwrap().clone()
    }

    /// Whether retried refusals are said on stderr: a read's once per
    /// command, each land resend. Off by default, so library callers stay
    /// quiet; the CLI turns it on except under `--json`, whose callers read
    /// the error object instead.
    pub fn with_busy_notes(mut self, yes: bool) -> Self {
        self.busy_notes = yes;
        self
    }

    /// While `req` has no answer, a line on stderr every [`WAIT_NOTE_EVERY`]:
    /// a server that accepted the request and hangs is otherwise silent
    /// until the timeout. Where stderr is not a terminal (a script, an
    /// agent, a log), only once per command, so a log shows why it paused
    /// without filling up. Only where busy notes are said (never `--json`),
    /// and not for blob transfers, which show progress. A request that asks
    /// the server to hold it (`wait`, a long poll) is meant to wait that
    /// long: its lines start only after that.
    fn wait_note(&self, req: &reqwest::blocking::Request) -> Option<WaitNote> {
        use std::io::IsTerminal;
        self.wait_note_on(req, std::io::stderr().is_terminal())
    }

    /// [`Client::wait_note`] with whether stderr is a terminal.
    fn wait_note_on(&self, req: &reqwest::blocking::Request, terminal: bool) -> Option<WaitNote> {
        if !self.busy_notes || req.url().path().contains("/v1/blobs") {
            return None;
        }
        if !terminal && self.wait_said.lock().unwrap().is_some() {
            return None;
        }
        let shown = self.shown.clone();
        let limit = req.timeout().copied().unwrap_or(REQUEST_TIMEOUT);
        Some(WaitNote::start(
            asked_hold(req.url()),
            WAIT_NOTE_EVERY,
            self.wait_said.clone(),
            !terminal,
            move |waited| eprintln!("{}", wait_line(&shown, waited, limit)),
        ))
    }

    /// One stderr line, the first time a command's read is refused and
    /// retried, so a busy read does not look hung.
    fn note_busy_read(&self, resp: &Response, wait: Duration) {
        use std::sync::atomic::Ordering;
        if !self.busy_notes || self.busy_noted.swap(true, Ordering::SeqCst) {
            return;
        }
        let reason = match resp.headers().get(REFUSED_HEADER) {
            Some(class) => format!("{} at its limit", class.to_str().unwrap_or("read")),
            None => "rate limited".to_string(),
        };
        eprintln!("{}", busy_read_line(&reason, wait));
    }

    /// One stderr line, as [`Client::note_busy_read`], for a read sent again
    /// after a 503 that did not promise that nothing was done ([`away`]).
    fn note_away_read(&self, wait: Duration) {
        use std::sync::atomic::Ordering;
        if !self.busy_notes || self.busy_noted.swap(true, Ordering::SeqCst) {
            return;
        }
        eprintln!(
            "the server is unavailable for now (often its database); trying again in {:.1}s",
            wait.as_secs_f64()
        );
    }

    /// Wait out one refusal for the body budget ([`no_room`]), the server's
    /// or the token's, which a whole fleet may share, and say so.
    /// The request was refused before its handler ran, like a land that was
    /// not admitted, and for the same reason, a crowd: so it may be sent
    /// again, and `room` is held to the same bound. `false`, without a
    /// pause, for any other answer, past the bound, or for a client that
    /// must not wait.
    fn wait_for_room(&self, resp: &Response, sent: Sent, room: &mut RoomWait) -> bool {
        no_room(resp) && self.wait_refused(retry_after(resp), sent, room)
    }

    /// [`Client::wait_for_room`] for an answer that stated `stated`: also for
    /// an upload its caller sends again
    /// ([`Client::returning_refused_uploads`]).
    pub(crate) fn wait_refused(
        &self,
        stated: Option<Duration>,
        sent: Sent,
        room: &mut RoomWait,
    ) -> bool {
        if !self.refusal_retries {
            return false;
        }
        let whole = self.body_went_out(sent, room);
        let waited = room.waited + sent.took;
        let Some(wait) = room.next(stated, sent, whole, self.admission_wait) else {
            return false;
        };
        self.note_refused(wait, waited);
        self.pause(wait);
        true
    }

    /// Whether a refused large body had gone out before its answer came. The
    /// server refuses at the head of a request, after a few round trips; a
    /// proxy that takes the whole body before it asks the server (nginx, as
    /// installed) spends all of it on every try. A small question now tells
    /// the two apart on a line of any length and a server of any load: the
    /// refusal of a new connection takes at most about five times as long.
    /// The question's own time counts as waited.
    fn body_went_out(&self, sent: Sent, room: &mut RoomWait) -> bool {
        if sent.bytes < LARGE_BODY || sent.took < ADMISSION_MIN_PAUSE {
            return false;
        }
        let asked = std::time::Instant::now();
        let health = self.http.get(self.url("/v1/health"));
        let answered = self.send_once(self.named(health).timeout(CONNECT_TIMEOUT));
        let asked = asked.elapsed();
        room.waited += asked;
        answered.is_ok() && sent.took > asked * 6
    }

    /// The error of a request that waited for room in the body budget.
    fn no_room_error(&self, resp: Response, room: RoomWait) -> CliError {
        waited_for_room(self.error_from(resp), room)
    }

    /// The stderr line of a request that waits for room in the body budget,
    /// at most one per [`WAIT_NOTE_EVERY`] from all of a command's requests:
    /// the wait can be minutes, and many of them wait at once.
    fn note_refused(&self, wait: Duration, waited: Duration) {
        if !self.busy_notes {
            return;
        }
        let now = std::time::Instant::now();
        let mut last = self.wait_said.lock().unwrap();
        if last.is_some_and(|t| now.duration_since(t) < WAIT_NOTE_EVERY) {
            return;
        }
        *last = Some(now);
        drop(last);
        eprintln!(
            "{} ({:.1}s of {}s waited)",
            busy_read_line(&format!("{REFUSED_BODY_BUDGET} at its limit"), wait),
            waited.as_secs_f64(),
            self.admission_wait.as_secs()
        );
    }

    /// Report a request the server refused before doing any work (`503` with
    /// `Leep-Refused`, ADR 0060) at once instead of waiting and trying
    /// again: for a caller that must not sleep, such as the MCP server,
    /// which hands the refusal and its `retry_after_ms` to the agent. Only a
    /// blob upload keeps its few short tries ([`BLOB_BUSY_WAIT`]).
    pub fn with_refusal_retries(mut self, yes: bool) -> Self {
        self.refusal_retries = yes;
        self
    }

    /// This client for a question whose answer only adds to the output of a
    /// command that is done: a busy server must not hold the command up.
    pub fn for_an_extra(&self) -> Client {
        self.clone().with_refusal_retries(false)
    }

    /// This client for a caller that sends an upload refused for the body
    /// budget again itself: the uploads of a commit can fill that budget, so
    /// one of them gives up its place before it waits (`snapshot::Width`).
    pub(crate) fn returning_refused_uploads(&self) -> Client {
        let mut own = self.clone();
        own.refused_uploads_return = own.refusal_retries;
        own
    }

    /// Wait this long for a busy server, not [`ADMISSION_WAIT`].
    #[cfg(test)]
    pub(crate) fn with_admission_wait(mut self, most: Duration) -> Self {
        self.admission_wait = most;
        self
    }

    /// Retry an indexing 503 at most `retries` times within `within`.
    pub fn with_index_retries(mut self, within: Duration, retries: u32) -> Self {
        self.index_retry = Some((within, retries));
        self
    }

    /// This client for several requests that share one time limit: one
    /// still open at `end` is cut off, and a read refused for now (429, or
    /// 503 with `Leep-Refused`) is not sent again after it.
    pub fn until(&self, end: std::time::Instant) -> Client {
        let mut own = self.clone();
        own.until = Some(end);
        own
    }

    /// `limit`, or what is left until [`Client::until`] if that is less.
    fn left(&self, limit: Duration) -> Duration {
        self.until.map_or(limit, |end| {
            limit.min(end.saturating_duration_since(std::time::Instant::now()))
        })
    }

    /// Ask index-backed queries for an answer at the newest indexed
    /// changeset when the index lags (`Leep-Indexing: stale-ok`), instead
    /// of waiting for it.
    pub fn with_stale_ok(mut self, yes: bool) -> Self {
        self.stale_ok = yes;
        self
    }

    /// An index-backed query: sent with `Leep-Indexing`, and retried while
    /// the server answers that its index is behind, for at most
    /// `LEEP_INDEX_WAIT` in all.
    fn indexed<T: DeserializeOwned>(&self, make: impl Fn() -> RequestBuilder) -> Result<T> {
        let mut index = self.new_index_wait();
        self.whole_json(true, true, || self.indexed_send(&make, &mut index))
    }

    /// The wait for a lagging index that one index-backed read starts with.
    fn new_index_wait(&self) -> IndexWait {
        let (limit, retries) = self.index_retry.unwrap_or((index_wait(), u32::MAX));
        IndexWait {
            started: std::time::Instant::now(),
            limit,
            retries,
        }
    }

    /// One try of [`Client::indexed`], answering the response itself, for
    /// callers that also read its headers. It waits for the index out of
    /// `index`, which every try of the read shares.
    fn indexed_send(
        &self,
        make: impl Fn() -> RequestBuilder,
        index: &mut IndexWait,
    ) -> Result<Response> {
        let value = if self.stale_ok {
            INDEXING_STALE_OK
        } else {
            INDEXING_RETRY
        };
        loop {
            match self.send(make().header(INDEXING_HEADER, value)) {
                Err(e) if e.kind() == ErrorKind::Indexing => {
                    let wait = Duration::from_millis(e.retry_after_ms().unwrap_or(1000))
                        .clamp(Duration::from_millis(100), MAX_RETRY_WAIT)
                        .min(index.limit.saturating_sub(index.started.elapsed()));
                    if index.retries == 0 || wait.is_zero() {
                        return Err(e);
                    }
                    index.retries -= 1;
                    eprintln!(
                        "{}, retrying in {}s",
                        e.message(),
                        wait.as_secs_f64().ceil()
                    );
                    self.pause(wait);
                }
                r => return r,
            }
        }
    }

    /// The server's address as configured, credential and all: for
    /// requests and the token store. Print it through `redact::url`.
    pub fn server(&self) -> &str {
        &self.base
    }

    /// The `X-Request-Id` this client sends: one per process (a CLI
    /// invocation) unless [`Client::new_request_id`] changed it.
    pub fn request_id(&self) -> String {
        self.request_id.lock().unwrap().clone()
    }

    /// Send a fresh request id from now on, in this client and its clones:
    /// for a long-running process that makes one call after another.
    pub fn new_request_id(&self) {
        *self.request_id.lock().unwrap() = random_request_id();
    }

    /// Let the next call use this client after a panic part way through
    /// one (leep-mcp answers such a call with an error and goes on): a
    /// lock held during the panic is released poisoned, and each of these
    /// holds one value a later call sets or reads whole, so it is taken as
    /// left.
    pub fn clear_poison(&self) {
        self.request_id.clear_poison();
        self.wait_said.clear_poison();
        self.session.clear_poison();
        self.notices.clear_poison();
        self.focus.clear_poison();
        self.refused_at.clear_poison();
        #[cfg(test)]
        if let Some(p) = &self.pauses {
            p.clear_poison();
        }
    }

    fn named(&self, req: RequestBuilder) -> RequestBuilder {
        let mut req = req.header(REQUEST_ID_HEADER, self.request_id());
        if let Some(k) = self.session() {
            req = req.header(SESSION_HEADER, k);
        }
        if self.notice_stops {
            req = req.header(NOTICE_STOPS_HEADER, "all");
        }
        match &self.notice_level {
            Some(l) => req.header(NOTICES_HEADER, l),
            None => req,
        }
    }

    /// Ask every answer for each notice that stops a land of the request's
    /// files, said before or not (`Leep-Notice-Stops: all`): for a caller
    /// that decides a land on them, as the MCP pre-flight check does.
    pub fn with_notice_stops(mut self, yes: bool) -> Self {
        self.notice_stops = yes;
        self
    }

    /// Keep `notices` until [`Client::take_notices`].
    fn gather(&self, notices: Vec<Notice>) {
        if !notices.is_empty() {
            self.notices.lock().unwrap().extend(notices);
        }
    }

    /// The notices answers carried since the last call (ADR 0096), each
    /// once, in the order they came.
    pub fn take_notices(&self) -> Vec<Notice> {
        let mut all = std::mem::take(&mut *self.notices.lock().unwrap());
        let mut seen = std::collections::BTreeSet::new();
        all.retain(|n| seen.insert(serde_json::to_string(n).unwrap_or_default()));
        all
    }

    /// The notices gathered so far, left for [`Client::take_notices`]: for
    /// a caller that decides something on them before they are shown.
    pub fn pending_notices(&self) -> Vec<Notice> {
        self.notices.lock().unwrap().clone()
    }

    /// Forget the gathered notices `shown` says were already shown (in a
    /// context pack printed with them), so none is said twice.
    pub fn forget_notices(&self, shown: impl Fn(&Notice) -> bool) {
        let gone: Vec<Notice> = {
            let mut all = self.notices.lock().unwrap();
            let (gone, kept) = std::mem::take(&mut *all).into_iter().partition(&shown);
            *all = kept;
            gone
        };
        self.focus.lock().unwrap().listed.extend(gone);
    }

    /// Share `focus`, filled in as the command runs: the files a create
    /// changes and the overlaps a command lists (ADR 0096, "The CLI says
    /// each notice once").
    pub fn with_notice_focus(mut self, focus: Arc<Mutex<NoticeFocus>>) -> Self {
        self.focus = focus;
        self
    }

    /// What the calls so far listed, taken (left empty): for a long-running
    /// caller that shows notices after each of its calls.
    pub fn take_notice_focus(&self) -> NoticeFocus {
        std::mem::take(&mut *self.focus.lock().unwrap())
    }

    /// Narrow the notices the command shows to `paths`.
    pub fn notices_about(&self, paths: impl IntoIterator<Item = String>) {
        self.focus.lock().unwrap().about(paths);
    }

    /// Whether [`Client::notices_now`] was called on this client or a clone.
    pub fn notices_asked(&self) -> bool {
        self.notices_asked
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether a request failed to connect in the last [`REFUSED_FOR`],
    /// with no answer since. Best-effort requests (notes and notices that
    /// only decorate a command's output) are then not sent: on Windows a
    /// connect to a closed port takes about 2 s, so an offline `status`
    /// would pay that for each of them.
    pub fn refused_lately(&self) -> bool {
        self.refused_at
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() < REFUSED_FOR)
    }

    /// The error for a best-effort request skipped by [`Self::refused_lately`].
    fn skip_if_refused(&self) -> Result<()> {
        if self.refused_lately() {
            return Err(CliError::new(
                ErrorKind::Unreachable,
                format!("cannot reach {}: it refused a moment ago", self.shown),
            ));
        }
        Ok(())
    }

    /// Note how a request ended, for [`Self::refused_lately`].
    fn heard<T>(&self, r: &std::result::Result<T, reqwest::Error>) {
        let mut at = self.refused_at.lock().unwrap();
        match r {
            Ok(_) => {
                *at = None;
                self.answered
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Err(e) if e.is_connect() => *at = Some(std::time::Instant::now()),
            Err(_) => {}
        }
    }

    /// Whether this client asks for no notices (`LEEP_NOTICE_LEVEL=off`).
    pub fn notices_off(&self) -> bool {
        self.notice_level.as_deref() == Some("off")
    }

    /// Mark the review requests or notes (`level`, ids) a command prints
    /// as listed: no notice repeats them.
    fn list_items(&self, level: &str, ids: impl IntoIterator<Item = u64>) {
        self.focus.lock().unwrap().list_items(level, ids);
    }

    /// Gather notices into `sink`, shared with other clients of one command.
    pub fn with_notice_sink(mut self, sink: Arc<Mutex<Vec<Notice>>>) -> Self {
        self.notices = sink;
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// A user error if [`EXTRA_HEADERS_ENV`] was malformed.
    fn usable(&self) -> Result<()> {
        match &self.bad_extra_headers {
            Some(why) => Err(CliError::user(why.to_string())),
            None => Ok(()),
        }
    }

    /// The refusal for a request that writes from inside a private
    /// checkout (`crate::private`). Every request goes through here: through
    /// [`Client::send`], or [`Client::send_once`] for one sent as built. The
    /// first also says what credentials were held back from this server.
    fn guard(&self, req: &reqwest::blocking::Request) -> Result<()> {
        crate::credentials::before_request();
        let path = req.url().path();
        let base = reqwest::Url::parse(&self.base)
            .map(|u| u.path().trim_end_matches('/').to_string())
            .unwrap_or_default();
        let path = path.strip_prefix(base.as_str()).unwrap_or(path);
        crate::private::check_request(req.method(), req.url(), path)?;
        crate::changes::sent(req.method().as_str(), path);
        Ok(())
    }

    /// One attempt, as built: what callers that read the status themselves
    /// send, still through [`Client::guard`].
    fn send_once(&self, req: RequestBuilder) -> Result<Response> {
        self.send_read(req, 0)
    }

    /// [`Client::send_once`], but a GET whose connection was lost is sent
    /// again up to `resends` times, as [`Client::send`] sends it: for a read
    /// whose status its caller reads itself and cannot do without.
    fn send_read(&self, req: RequestBuilder, resends: u32) -> Result<Response> {
        self.usable()?;
        let (http, built) = req.build_split();
        let built = built
            .map_err(|e| CliError::user(leep_core::redact::text(&format!("bad request: {e}"))))?;
        let limit = built.timeout().copied().unwrap_or(REQUEST_TIMEOUT);
        let read = built.method() == reqwest::Method::GET;
        let mut current = built;
        let mut drops = 0;
        loop {
            self.guard(&current)?;
            let spare = (read && drops < resends)
                .then(|| current.try_clone())
                .flatten();
            let r = http.execute(current);
            self.heard(&r);
            match (r, spare) {
                (Err(e), Some(next)) if dropped(&e) => {
                    let pause = jittered(DROPPED_PAUSE * 2u32.pow(drops));
                    if pause > self.left(pause) {
                        return Err(self.unreachable(e, limit, read));
                    }
                    self.pause(pause);
                    drops += 1;
                    current = next;
                }
                (r, _) => return r.map_err(|e| self.unreachable(e, limit, read)),
            }
        }
    }

    fn send(&self, req: RequestBuilder) -> Result<Response> {
        self.usable().map_err(unsent)?;
        let (http, built) = self.named(req).build_split();
        let mut built = built
            .map_err(|e| CliError::user(leep_core::redact::text(&format!("bad request: {e}"))))
            .map_err(unsent)?;
        let mut limit = limit_of(&mut built);
        // A client with a time limit for all its requests ([`Client::until`]).
        // With none of it left the request is not sent: a timeout of zero
        // must not read as no limit.
        if self.until.is_some() {
            limit = self.left(limit);
            if limit.is_zero() {
                return Err(unsent(CliError::new(
                    ErrorKind::Timeout,
                    "not sent: the time allowed for it was already spent",
                )));
            }
            *built.timeout_mut() = Some(limit);
        }
        let read = built.method() == reqwest::Method::GET;
        // `POST /v1/context` is a query (ADR 0097): sent again on a shed
        // or a rate limit like a search.
        let idempotent = built.method() == reqwest::Method::GET
            || (built.method() == reqwest::Method::POST
                && built.url().path().ends_with("/v1/context"));
        let blob_upload = (built.method() == reqwest::Method::PUT
            && built.url().path().starts_with("/v1/blobs/"))
            || (built.method() == reqwest::Method::POST
                && built.url().path().ends_with("/v1/blobs/upload"));
        let repeatable = resendable(&built);
        // The body budget refuses before the handler of any route, so
        // anything may be sent again after it. A land and a submit wait in
        // their callers, which count every refusal of a land together.
        let askable = !["/v1/land", "/v1/submit"]
            .iter()
            .any(|p| built.url().path().ends_with(p));
        let asked = (built.method().to_string(), built.url().clone());
        let mut current = built;
        let mut attempt = 1;
        let mut drops = 0;
        let mut refusals = 0;
        let mut waited = Duration::ZERO;
        let mut room = RoomWait::default();
        // A read waits out one 503 that said when to come back ([`away`]).
        let mut away_waited = false;
        loop {
            // Each pass: a mark set during a back-off stops the resend.
            let first = attempt == 1 && drops == 0 && refusals == 0;
            self.guard(&current)
                .map_err(|e| if first { unsent(e) } else { e })?;
            let spare = if askable { current.try_clone() } else { None };
            let note = self.wait_note(&current);
            let bytes = current.body().and_then(|b| b.as_bytes());
            let bytes = bytes.map_or(0, |b| b.len() as u64);
            let sent = std::time::Instant::now();
            let r = http.execute(current);
            let took = sent.elapsed();
            drop(note);
            self.heard(&r);
            let resp = match (r, spare.as_ref()) {
                (Err(e), Some(_)) if repeatable && drops < DROPPED_RESENDS && dropped(&e) => {
                    self.pause(jittered(DROPPED_PAUSE * 2u32.pow(drops)));
                    drops += 1;
                    current = spare.expect("matched above");
                    continue;
                }
                (r, _) => r.map_err(|e| self.unreachable(e, limit, read))?,
            };
            // The server's version and features ride on every answer (ADR 0120).
            crate::skew::observe(resp.headers());
            let status = resp.status();
            if status.is_success() {
                return match self.sent_to_login(&asked.0, &asked.1, &resp) {
                    Some(e) => Err(e),
                    None => Ok(resp),
                };
            }
            if blob_upload && self.refused_uploads_return && no_room(&resp) {
                return Err(self.error_from(resp));
            }
            if askable && self.refusal_retries && no_room(&resp) {
                if let Some(next) =
                    spare.filter(|_| self.wait_for_room(&resp, Sent { bytes, took }, &mut room))
                {
                    refusals += 1;
                    current = next;
                    continue;
                }
                return Err(self.no_room_error(resp, room));
            }
            if status == StatusCode::TOO_MANY_REQUESTS && idempotent && attempt < MAX_ATTEMPTS {
                if let (Some(next), Some(wait)) = (
                    spare,
                    retry_after(&resp)
                        .filter(|w| *w <= MAX_RETRY_WAIT)
                        .map(|w| jittered(w).min(MAX_RETRY_WAIT))
                        .filter(|w| *w <= self.left(*w)),
                ) {
                    self.note_busy_read(&resp, wait);
                    self.pause(wait);
                    attempt += 1;
                    current = next;
                    continue;
                }
                return Err(self.error_from(resp));
            }
            if status == StatusCode::SERVICE_UNAVAILABLE
                && idempotent
                && self.refusal_retries
                && attempt < MAX_ATTEMPTS
                && resp.headers().contains_key(REFUSED_HEADER)
            {
                // Refused before any work, so trying again is safe. A
                // longer pause than MAX_RETRY_WAIT is reported, not waited.
                if let (Some(next), Some(wait)) = (
                    spare,
                    retry_after(&resp)
                        .filter(|w| *w <= MAX_RETRY_WAIT)
                        .map(|w| jittered(w).min(MAX_RETRY_WAIT))
                        .filter(|w| *w <= self.left(*w)),
                ) {
                    self.note_busy_read(&resp, wait);
                    self.pause(wait);
                    attempt += 1;
                    current = next;
                    continue;
                }
                return Err(self.error_from(resp));
            }
            if read && !away_waited && self.refusal_retries && away(&resp) {
                // Sending a read again is safe whatever the server did; once
                // only, as an outage longer than the stated pause is reported.
                if let (Some(next), Some(wait)) = (
                    spare,
                    retry_after(&resp)
                        .filter(|w| *w <= MAX_RETRY_WAIT)
                        .map(|w| jittered(w).min(MAX_RETRY_WAIT))
                        .filter(|w| *w <= self.left(*w)),
                ) {
                    self.note_away_read(wait);
                    self.pause(wait);
                    away_waited = true;
                    attempt += 1;
                    current = next;
                    continue;
                }
                return Err(self.error_from(resp));
            }
            if status == StatusCode::SERVICE_UNAVAILABLE
                && blob_upload
                && attempt < BLOB_BUSY_ATTEMPTS
            {
                // Only a stated pause: a bare 503 is a failing server.
                let stated = resp.headers().contains_key(RETRY_AFTER)
                    && !resp.headers().contains_key(INDEXING_HEADER);
                if let (Some(next), Some(wait)) = (
                    spare,
                    retry_after(&resp).filter(|w| stated && waited + *w <= BLOB_BUSY_WAIT),
                ) {
                    self.pause(wait);
                    waited += wait;
                    attempt += 1;
                    current = next;
                    continue;
                }
            }
            return Err(self.error_from(resp));
        }
    }

    /// A page something in front of the server answered after redirecting
    /// the request to another path at the same address (its login page,
    /// say): the request never reached the endpoint it was sent to, as a
    /// gateway redirects instead of passing a request on.
    fn sent_to_login(
        &self,
        method: &str,
        asked: &reqwest::Url,
        resp: &Response,
    ) -> Option<CliError> {
        let page = content_type(resp.headers()).is_some_and(|c| is_html("", Some(&c)));
        if resp.url().path() == asked.path() || names_leep(resp.headers()) || !page {
            return None;
        }
        Some(
            CliError::user(format!(
                "{} answered {method} {} with a redirect to {}, a page rather than Leep's \
                 answer; the request was not passed on to the server",
                self.shown,
                asked.path(),
                crate::redirect::shown(resp.url())
            ))
            .with_hint(
                "usually a gateway in front of the server asking for a login, because its \
                 service token is missing or has expired: check LEEP_EXTRA_HEADERS, and the \
                 URL with `leep whoami`",
            )
            .with_request_id(Some(self.request_id()))
            .with_delivery(Delivery::Foreign),
        )
    }

    fn error_from(&self, resp: Response) -> CliError {
        let sent = self.request_id();
        let (e, echoed) = error_from(resp, self.has_token, &sent);
        next_step(e, &self.base, echoed)
    }

    /// A request that never got an answer within `limit` (its own time
    /// limit). A timed-out write may have taken effect; a read or a refused
    /// connection did not.
    fn unreachable(&self, e: reqwest::Error, limit: Duration, read: bool) -> CliError {
        if let Some(refused) = crate::redirect::refusal(&self.shown, &e) {
            return refused.with_hint(crate::redirect::ELSEWHERE_HINT);
        }
        if let Some(auth) = proxy_refusal(&e) {
            let host = e
                .url()
                .and_then(|u| u.host_str())
                .map(str::to_string)
                .unwrap_or_else(|| self.shown.clone());
            // hyper-util keeps no status for a non-407 refusal: a 403 from an
            // allow-list is the common case, but a 502/503 from a proxy whose
            // upstream is down reads the same, so the hint names both.
            let (what, hint) = if auth {
                (
                    format!("asked for proxy authentication (407) instead of connecting to {host}"),
                    format!(
                        "the proxy in HTTPS_PROXY wants credentials: put them in its URL \
                         (http://USER:PASS@HOST:PORT), or have {host} allowed without them"
                    ),
                )
            } else {
                (
                    format!("refused to connect to {host} (its CONNECT answer was not 200)"),
                    format!(
                        "most likely the network allow-list in front of this machine \
                         (HTTPS_PROXY) does not include {host}, and running the command \
                         again will not help: add {host} to it, or point --server / \
                         LEEP_SERVER at a host it allows. If {host} is allowed, the proxy \
                         or the server may be down"
                    ),
                )
            };
            // No request id: the request never left the proxy.
            return CliError::user(format!(
                "cannot reach {}: the HTTPS proxy {what}",
                self.shown
            ))
            .with_hint(hint)
            .with_delivery(Delivery::NotSent);
        }
        let kind = if e.is_timeout() {
            ErrorKind::Timeout
        } else {
            ErrorKind::Unreachable
        };
        let why = leep_core::redact::text(&e.to_string());
        // The server's address is right once it took a connection, for this
        // request or an earlier one: a lost connection is not a wrong URL.
        let answered = self.answered.load(std::sync::atomic::Ordering::Relaxed);
        let (message, hint) = if e.is_timeout() {
            (
                format!("cannot reach {}: {why}", self.shown),
                timeout_hint(e.is_connect(), limit, read),
            )
        } else if e.is_redirect() {
            // Only a loop at the same address gets here: a redirect elsewhere
            // is refused above.
            (
                format!(
                    "{} answered with redirects that did not end: {why}",
                    self.shown
                ),
                "the server, or something in front of it, sends this request round a loop \
                 of redirects at its own address: check the address (`leep whoami` says \
                 where it comes from) and the redirects set up in front of the server"
                    .to_string(),
            )
        } else if !e.is_connect() {
            // The connection may have gone while the request was still being
            // sent, or after: only that no answer came is known.
            (
                format!(
                    "the connection to {} was lost before its answer came: {why}",
                    self.shown
                ),
                lost_answer_hint(read),
            )
        } else if answered {
            (
                format!("{} stopped answering: {why}", self.shown),
                "it answered earlier requests, so its address is right: it may be \
                 restarting or too busy. This request was not sent; run the same command \
                 again in a moment"
                    .to_string(),
            )
        } else {
            (
                format!("cannot reach {}: {why}", self.shown),
                "check the URL and that leep-server runs there (`curl URL/v1/ready`); \
                 `leep whoami` shows which server is asked and where its URL comes from \
                 (--server, LEEP_SERVER or .leep/config.json)"
                    .to_string(),
            )
        };
        CliError::new(kind, message)
            .with_hint(hint)
            .with_request_id(Some(self.request_id()))
            .with_delivery(if e.is_connect() {
                Delivery::NotSent
            } else {
                Delivery::Unknown
            })
    }

    fn json<T: DeserializeOwned>(&self, req: RequestBuilder) -> Result<T> {
        let (http, built) = req.build_split();
        let built = built
            .map_err(|e| CliError::user(leep_core::redact::text(&format!("bad request: {e}"))))
            .map_err(unsent)?;
        let again = resendable(&built);
        let read = built.method() == reqwest::Method::GET;
        let mut once = Some(built);
        self.whole_json(again, read, || {
            // What is sent again has a body in memory (or none), so it clones.
            let next = match &once {
                Some(b) if again => b.try_clone(),
                _ => once.take(),
            };
            let next = next.expect("a request is sent once, or can be sent again");
            self.send(RequestBuilder::from_parts(http.clone(), next))
        })
    }

    /// The JSON answer to the request `send` sends. One whose answer broke
    /// off before its end is sent again when it would be after a lost
    /// connection (`again`, [`resendable`]): [`DROPPED_RESENDS`] times,
    /// after [`DROPPED_PAUSE`] doubling; no new try starts after
    /// [`Client::until`]. An answer that came whole and does not decode is
    /// not asked for again: the same bytes would come. A cut answer given
    /// up on says so, and for a write (not a `read`) that it may have taken
    /// effect.
    fn whole_json<T: DeserializeOwned>(
        &self,
        again: bool,
        read: bool,
        mut send: impl FnMut() -> Result<Response>,
    ) -> Result<T> {
        let mut cuts = 0;
        loop {
            let resp = send()?;
            let (e, got) = match read_bytes(resp, MAX_JSON_ANSWER) {
                Ok(bytes) => return decode_json(&bytes, MAX_JSON_ANSWER),
                Err(cut) => cut,
            };
            if !cut_short(&e) {
                return Err(bad_answer(e));
            }
            let pause = jittered(DROPPED_PAUSE * 2u32.pow(cuts));
            if !again || cuts >= DROPPED_RESENDS || pause > self.left(pause) {
                return Err(self.cut_off(e, got, read));
            }
            self.pause(pause);
            cuts += 1;
        }
    }

    /// An answer's JSON, sent once: one that broke off is told as
    /// [`Client::cut_off`] says, not as an answer that does not decode.
    fn answer_json<T: DeserializeOwned>(&self, resp: Response, read: bool) -> Result<T> {
        match read_bytes(resp, MAX_JSON_ANSWER) {
            Ok(bytes) => decode_json(&bytes, MAX_JSON_ANSWER),
            Err((e, got)) if cut_short(&e) => Err(self.cut_off(e, got, read)),
            Err((e, _)) => Err(bad_answer(e)),
        }
    }

    /// The error of an answer that broke off after `got` bytes of its body.
    fn cut_off(&self, e: std::io::Error, got: usize, read: bool) -> CliError {
        CliError::server(format!(
            "the answer from {} was cut off after {got} bytes: {}",
            self.shown,
            leep_core::redact::text(&e.to_string())
        ))
        .retryable(false)
        .with_hint(lost_answer_hint(read))
        .with_request_id(Some(self.request_id()))
        .with_delivery(Delivery::Unreadable)
    }

    /// The features `GET /v1/ready` advertises in a ready document, from a
    /// 200 or a 503 (stores down); none from a server too old to name any
    /// (a ready document without the field). When `/v1/ready` gives nothing
    /// usable (a gateway's page or JSON, a proxy that does not route the
    /// path, an old server's 404), the features the headers of this
    /// process's other answers named (ADR 0120). An error only when neither
    /// says anything, so that a client never mistakes an outage, or
    /// something in front of the server, for a server without a feature.
    pub fn server_features(&self) -> Result<Vec<String>> {
        self.features_within(0)
    }

    /// [`Client::server_features`] for a step that cannot go on without
    /// them: `GET /v1/ready` is sent again after a lost connection, as any
    /// other read is. The plain form sends it once: it reads the status
    /// itself (a 503 there is a ready document, not a refusal to wait out),
    /// and its other callers only pick a way that is safe either way, or
    /// have a short time limit of their own.
    pub fn needed_features(&self) -> Result<Vec<String>> {
        self.features_within(DROPPED_RESENDS)
    }

    /// [`Client::server_features`], its `/v1/ready` sent again up to
    /// `resends` times after a lost connection.
    fn features_within(&self, resends: u32) -> Result<Vec<String>> {
        let resp = self.send_read(self.named(self.http.get(self.url("/v1/ready"))), resends)?;
        crate::skew::observe(resp.headers());
        let named = || {
            crate::skew::seen()
                .map(|i| i.features)
                .filter(|f| !f.is_empty())
        };
        let status = resp.status();
        if ![
            StatusCode::OK,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::NOT_FOUND,
        ]
        .contains(&status)
        {
            return match named() {
                Some(f) => Ok(f),
                None => Err(self.error_from(resp)),
            };
        }
        let version = names_leep(resp.headers());
        let echoed = resp.headers().contains_key(REQUEST_ID_HEADER);
        let ct = content_type(resp.headers());
        let body = read_text(resp);
        let html = is_html(&body, ct.as_deref());
        let leep = from_leep(version, echoed, html);
        if status != StatusCode::NOT_FOUND {
            if let Some(features) = ready_features(&body, leep) {
                return Ok(features);
            }
        }
        if let Some(f) = named() {
            return Ok(f);
        }
        // No answer of this process named them yet (`/v1/ready` was its first
        // request): any answer of leep-server's does, an error included.
        if let Ok(r) = self.send_once(self.named(self.http.get(self.url("/v1/health")))) {
            crate::skew::observe(r.headers());
        }
        if let Some(f) = named() {
            return Ok(f);
        }
        if status == StatusCode::NOT_FOUND {
            // leep-server's own 404: a server without `/v1/ready`.
            if leep {
                return Ok(Vec::new());
            }
            return Err(if body.trim().is_empty() {
                CliError::server(
                    "GET /v1/ready answered 404, and no answer named the server's features: \
                     cannot tell what this server supports",
                )
                .retryable(false)
                .with_hint(
                    "a server from before `/v1/ready`, or a proxy in front that does not pass \
                     the path on; check the URL with `leep whoami`",
                )
            } else {
                foreign_not_found(self.has_token)
            }
            .with_request_id(Some(self.request_id()))
            .with_http_status(404));
        }
        let shown = foreign_message(status, leep, foreign_text(&body, html));
        let e = if status == StatusCode::OK {
            // What a login page in front of the server looks like once its
            // redirect was followed; as for any answer that does not decode.
            CliError::server(format!(
                "bad response from server: GET /v1/ready answered with {}, not Leep's ready \
                 document",
                shown.trim_start_matches("server: ")
            ))
            .retryable(false)
            .with_hint(
                "something in front of the server answered instead of leep-server, often a \
                 gateway's login page because its service token is missing or has expired: \
                 check LEEP_EXTRA_HEADERS, and the URL with `leep whoami`",
            )
        } else {
            CliError::server(shown)
        };
        let e = e
            .with_request_id(Some(self.request_id()))
            .with_http_status(status.as_u16());
        Err(next_step(e, &self.base, echoed && leep))
    }

    /// The server's features as the headers of an answer this process
    /// already had named them (ADR 0120), so this usually costs no
    /// request. [`Client::server_features`] when no answer named any: one
    /// without the headers, or with the version alone (something in
    /// between dropped the features header; every server that sends the
    /// headers names at least one feature). For a choice that is safe
    /// either way, as batching is.
    pub fn known_features(&self) -> Result<Vec<String>> {
        match crate::skew::seen() {
            Some(info) if !info.features.is_empty() => Ok(info.features),
            _ => self.server_features(),
        }
    }

    /// Whether requests carry a token.
    pub fn has_token(&self) -> bool {
        self.has_token
    }

    pub fn health(&self) -> Result<()> {
        self.send(self.http.get(self.url("/v1/health"))).map(|_| ())
    }

    pub fn put_blob(&self, hash: &Hash, data: Vec<u8>) -> Result<()> {
        self.send(
            self.http
                .put(self.url(&format!("/v1/blobs/{hash}")))
                .header(CONTENT_TYPE, "application/octet-stream")
                .body(data),
        )
        .map(|_| ())
    }

    /// One `POST /v1/blobs/upload` (ADR 0134): `body` is a batch framed by
    /// [`leep_core::blob_batch::Encoder`]. Only for a server whose features
    /// name [`FEATURE_BLOB_UPLOAD_BATCH`]. `timeout`, sized by the caller
    /// from the body, bounds each attempt, not the call: [`Client::send`]
    /// sends the batch again after a dropped connection or a 503 with a
    /// stated pause, each time with a new `timeout`. A refusal of the path
    /// itself (a 413, or a 404, 405 or 411 that is not Leep's own answer,
    /// as a proxy gives) is [`BatchPut::Refused`], not an error: the caller
    /// sends the blobs one at a time instead.
    pub fn put_blob_batch(&self, body: Vec<u8>, timeout: Duration) -> Result<BatchPut> {
        let req = self
            .http
            .post(self.url("/v1/blobs/upload"))
            .header(CONTENT_TYPE, "application/octet-stream")
            .timeout(timeout)
            .body(body);
        match self.send(req) {
            Ok(resp) => {
                let r: BlobUploadResponse = read_json(resp).map_err(|e| {
                    CliError::server(format!("the answer to a blob batch did not parse: {e}"))
                })?;
                Ok(BatchPut::Stored(r.stored))
            }
            Err(e) => match e.http_status() {
                Some(413) => Ok(BatchPut::Refused(413)),
                Some(s @ (404 | 405 | 411)) if e.server_code().is_none() => {
                    Ok(BatchPut::Refused(s))
                }
                _ => Err(e),
            },
        }
    }

    /// A blob's bytes, not yet verified, read with the limits of
    /// [`Client::download`]: a stalled one fails in seconds, a slow one
    /// that still receives is never cut off.
    pub fn get_blob(&self, hash: &Hash) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        self.get_blob_with(hash, &mut |chunk| {
            data.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(data)
    }

    /// [`Client::get_blob`] sent once and given up after `timeout`, body
    /// included: for a read that must not hold its command up.
    pub fn get_blob_once(&self, hash: &Hash, timeout: Duration) -> Result<Vec<u8>> {
        use std::io::Read;
        self.skip_if_refused()?;
        let req = self.http.get(self.url(&format!("/v1/blobs/{hash}")));
        let resp = self.send_once(self.named(req.timeout(timeout)))?;
        crate::skew::observe(resp.headers());
        if !resp.status().is_success() {
            return Err(self.error_from(resp));
        }
        let mut data = Vec::new();
        resp.take(MAX_BLOB_ONCE + 1)
            .read_to_end(&mut data)
            .map_err(bad_answer)?;
        if data.len() as u64 > MAX_BLOB_ONCE {
            return Err(bad_answer(format_args!(
                "blob {hash} is larger than {MAX_BLOB_ONCE} bytes"
            )));
        }
        Ok(data)
    }

    /// [`Client::get_blob`], handing the bytes to `chunk` as they come.
    pub fn get_blob_with(
        &self,
        hash: &Hash,
        chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.download(
            self.http.get(self.url(&format!("/v1/blobs/{hash}"))),
            &format!("blob {hash}"),
            chunk,
        )
    }

    /// One `POST /v1/blobs/batch` (ADR 0111), its answer framed as
    /// [`leep_core::blob_batch`] says and handed to `chunk` as it comes,
    /// not yet verified. Only for a server whose features name
    /// [`FEATURE_BLOB_BATCH`]; `zstd` asks for zstd records (ADR 0148), only
    /// of a server that names [`leep_core::api::FEATURE_BLOB_BATCH_ZSTD`].
    pub fn get_blobs(
        &self,
        hashes: &[Hash],
        max_bytes: Option<u64>,
        zstd: bool,
        chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let req = BlobBatchRequest {
            hashes: hashes.to_vec(),
            max_bytes,
            encodings: match zstd {
                true => vec![leep_core::api::ENCODING_ZSTD.to_string()],
                false => Vec::new(),
            },
        };
        self.download(
            self.http.post(self.url("/v1/blobs/batch")).json(&req),
            "a blob batch",
            chunk,
        )
    }

    /// Send `req` and hand its answer's body to `chunk` piece by piece, on
    /// this thread. The blocking client has no limit on the time between
    /// bytes, only on the whole request, which a slow link must not meet;
    /// so a helper thread sends and reads, and passes each piece over a
    /// channel of [`DOWNLOAD_QUEUE`] pieces. This thread waits at most
    /// [`DOWNLOAD_HEADERS_LIMIT`] for the answer to start and
    /// [`DOWNLOAD_STALL_LIMIT`] for each next piece; then the try is
    /// dropped as a [`ErrorKind::Timeout`]. Time spent in `chunk` (our own
    /// disk) is not counted, and a full channel holds the helper back.
    ///
    /// A dropped try hands nothing more to anyone: the channel is gone, so
    /// the helper stops at its next piece. One stuck in a read is left to
    /// end with its connection (TCP keepalive) or its request
    /// ([`DOWNLOAD_REQUEST_LIMIT`]); at most [`MAX_LEFT_BEHIND`] such
    /// helpers wait at once, and past that a download fails at once.
    pub fn download(
        &self,
        req: RequestBuilder,
        what: &str,
        chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.download_with(req, what, download_limits(), chunk)
    }

    /// [`Client::download`] waiting `first` for the answer to start and
    /// `then` for each next piece.
    fn download_with(
        &self,
        req: RequestBuilder,
        what: &str,
        (first, then): (Duration, Duration),
        chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        use std::sync::atomic::Ordering;
        use std::sync::mpsc::{sync_channel, RecvTimeoutError};
        if LEFT_BEHIND.load(Ordering::Relaxed) >= MAX_LEFT_BEHIND {
            return Err(CliError::new(
                ErrorKind::Timeout,
                format!(
                    "download of {what} not started: {MAX_LEFT_BEHIND} earlier downloads are \
                     still held by connections that stopped sending"
                ),
            )
            .retryable(true));
        }
        let (tx, rx) = sync_channel::<Piece>(DOWNLOAD_QUEUE);
        let state = Arc::new(std::sync::atomic::AtomicU8::new(RUNNING));
        let helper = Helper(state.clone(), &LEFT_BEHIND);
        let client = self.clone();
        let req = req.timeout(self.left(DOWNLOAD_REQUEST_LIMIT));
        let label = what.to_string();
        std::thread::Builder::new()
            .name("leep-download".into())
            .spawn(move || {
                let _done = Finished(state, &LEFT_BEHIND);
                let mut resp = match client.send(req) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = tx.send(Piece::Failed(e));
                        return;
                    }
                };
                if tx.send(Piece::Started).is_err() {
                    return;
                }
                loop {
                    let mut buf = vec![0u8; DOWNLOAD_PIECE];
                    let piece = match std::io::Read::read(&mut resp, &mut buf) {
                        Ok(0) => Piece::End,
                        Ok(n) => {
                            // A short read keeps only its bytes: the queue
                            // holds pieces of every download in flight.
                            buf.truncate(n);
                            buf.shrink_to_fit();
                            Piece::Bytes(buf)
                        }
                        Err(e) => Piece::Failed(read_failed(&label, &e)),
                    };
                    let last = !matches!(piece, Piece::Bytes(_));
                    // Refused once the try was dropped: nothing more goes.
                    if tx.send(piece).is_err() || last {
                        return;
                    }
                }
            })
            .map_err(|e| {
                // No helper runs, so none is left behind.
                helper.finish();
                CliError::server(format!("could not start a download: {e}"))
            })?;
        let mut started = false;
        loop {
            let limit = self.left(if started { then } else { first });
            match rx.recv_timeout(limit) {
                Ok(Piece::Started) => started = true,
                Ok(Piece::Bytes(b)) => chunk(&b)?,
                Ok(Piece::End) => {
                    helper.finish();
                    return Ok(());
                }
                Ok(Piece::Failed(e)) => {
                    helper.finish();
                    return Err(e);
                }
                Err(RecvTimeoutError::Timeout) => {
                    let what_came = if started { "no data" } else { "no answer" };
                    return Err(CliError::new(
                        ErrorKind::Timeout,
                        format!(
                            "{what_came} from the server for {} while downloading {what}",
                            seconds(limit)
                        ),
                    )
                    .retryable(true));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(CliError::server(format!(
                        "the download of {what} ended without an answer"
                    ))
                    .retryable(true));
                }
            }
        }
    }

    /// Asks in requests of [`MISSING_BLOBS_CHUNK`] hashes, well under the
    /// server's cap and a read token's body limit.
    pub fn missing_blobs(&self, hashes: Vec<Hash>) -> Result<Vec<Hash>> {
        let mut missing = Vec::new();
        for chunk in hashes.chunks(MISSING_BLOBS_CHUNK) {
            let r: MissingBlobsResponse =
                self.json(self.http.post(self.url("/v1/blobs/missing")).json(
                    &MissingBlobsRequest {
                        hashes: chunk.to_vec(),
                    },
                ))?;
            missing.extend(r.missing);
        }
        Ok(missing)
    }

    /// [`Client::missing_blobs`] for a few hashes, asked once within
    /// `limit`: for a question whose answer is optional, where waiting
    /// for the usual timeout or trying again would only hold the command.
    pub fn missing_blobs_once(&self, hashes: Vec<Hash>, limit: Duration) -> Result<Vec<Hash>> {
        let req = self
            .http
            .post(self.url("/v1/blobs/missing"))
            .json(&MissingBlobsRequest { hashes });
        let r: MissingBlobsResponse = self.json_once(req, limit)?;
        Ok(r.missing)
    }

    /// Store `cs`, naming the client's target ref (if set) as where the
    /// work is meant to land.
    pub fn create_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
        self.create_changeset_for(cs, self.target_ref.as_deref())
    }

    /// Store `cs`, sending `target_ref` as `Leep-Target-Ref`: a session
    /// the server infers from the changeset records it, so it hears of
    /// lands there (ADR 0095 amendment). A server that does not know the
    /// header ignores it.
    pub fn create_changeset_for(
        &self,
        cs: &Changeset,
        target_ref: Option<&str>,
    ) -> Result<ChangesetId> {
        Ok(self.create(cs, target_ref, None)?.id)
    }

    /// Store `cs` as a squash of `tip` (ADR 0129): the server checks the
    /// claim, and keeps it beside the changeset so merges of branches
    /// stacked on `tip` find their base. Answers the id and the tip the
    /// server recorded: `None` from a server that does not know claims. A
    /// claim the server refuses is an error naming `squash_of=`.
    pub fn create_squash(
        &self,
        cs: &Changeset,
        tip: ChangesetId,
    ) -> Result<(ChangesetId, Option<ChangesetId>)> {
        let r = self.create(cs, self.target_ref.as_deref(), Some(tip))?;
        Ok((r.id, r.squash_of))
    }

    fn create(
        &self,
        cs: &Changeset,
        target_ref: Option<&str>,
        squash_of: Option<ChangesetId>,
    ) -> Result<CreateChangesetResponse> {
        let path = match squash_of {
            Some(tip) => format!("/v1/changesets?squash_of={tip}"),
            None => "/v1/changesets".to_string(),
        };
        let mut req = self.http.post(self.url(&path)).json(cs);
        if let Some(t) = target_ref.filter(|t| HeaderValue::from_str(t).is_ok()) {
            req = req.header(TARGET_REF_HEADER, t);
        }
        let mut r: CreateChangesetResponse = self.json(req)?;
        self.notices_about(cs.changes.keys().map(|p| p.as_str().to_string()));
        self.gather(std::mem::take(&mut r.notices));
        Ok(r)
    }

    /// Whether a change whose files are `bytes` in all goes with
    /// [`Client::submit`]: small, to a server that named the feature in an
    /// answer this process already had, and not turned off with
    /// `LEEP_SUBMIT=0` or, lately, in front of the server
    /// ([`PathRefused`]). Never a request of its own: every server with the
    /// feature names it on each answer (ADR 0120).
    pub fn submits(&self, files: usize, bytes: u64) -> bool {
        files <= leep_core::api::MAX_BLOB_UPLOAD_BATCH
            && bytes <= SUBMIT_FILES_MAX
            && std::env::var("LEEP_SUBMIT").map_or(true, |v| v.trim() != "0")
            && crate::skew::seen().is_some_and(|i| i.features.iter().any(|f| f == FEATURE_SUBMIT))
            && !self.submit_path().holds(std::time::Instant::now())
    }

    fn submit_path(&self) -> std::sync::MutexGuard<'_, PathRefused> {
        self.submit_path.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `POST /v1/submit` (ADR 0150): store `files` and `cs`, and land it if
    /// `land` is given, in one request, sent once. Whatever keeps the answer
    /// from settling it is [`Submitted::Separately`], not an error: the
    /// separate requests then do the same work, finding what was stored, and
    /// the land's id keeps a land that did happen from happening twice.
    /// Without `target_ref` the client's is named, as for a create.
    pub fn submit(
        &self,
        cs: &Changeset,
        files: &BTreeMap<Hash, Vec<u8>>,
        target_ref: Option<&str>,
        land: Option<&SubmitLand>,
    ) -> Result<Submitted> {
        let json = |e: serde_json::Error| CliError::user(format!("bad request: {e}"));
        let mut batch = leep_core::blob_batch::Encoder::new();
        for (hash, data) in files {
            batch.blob(hash, data);
        }
        let changeset = serde_json::to_vec(cs).map_err(json)?;
        let land = land.map(serde_json::to_vec).transpose().map_err(json)?;
        let body = leep_core::submit::encode(&leep_core::submit::Parts {
            changeset: &changeset,
            land: land.as_deref(),
            files: &batch.finish(),
        })?;
        // A long message or many paths can outgrow the server's cap.
        if body.len() as u64 > leep_core::api::MAX_SUBMIT_BYTES {
            return Ok(Submitted::Separately {
                may_have_landed: false,
            });
        }
        let mut req = self
            .http
            .post(self.url("/v1/submit"))
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(body);
        if let Some(t) = target_ref
            .or(self.target_ref.as_deref())
            .filter(|t| HeaderValue::from_str(t).is_ok())
        {
            req = req.header(TARGET_REF_HEADER, t);
        }
        let keep = |stored: SubmitStored| {
            self.notices_about(cs.changes.keys().map(|p| p.as_str().to_string()));
            self.gather(stored.notices);
        };
        let may_have_landed = land.is_some();
        let id = cs.id();
        match self.json::<serde_json::Value>(req) {
            Ok(mut v) => {
                let answer = v.get_mut("land").map(serde_json::Value::take);
                let Ok(r) = serde_json::from_value::<SubmitResponse>(v) else {
                    return Ok(Submitted::Separately { may_have_landed });
                };
                // An answer about another changeset is not this one's.
                if r.stored.changeset != Some(id) {
                    return Ok(Submitted::Separately { may_have_landed });
                }
                self.submit_path().answered();
                let land = match answer.filter(|a| !a.is_null()) {
                    Some(a) => match self.land_answer(a) {
                        Ok(reply) => Some(Ok(reply)),
                        Err(_) => return Ok(Submitted::Separately { may_have_landed }),
                    },
                    None => None,
                };
                keep(r.stored);
                Ok(Submitted::Stored {
                    id,
                    stopped: r.stopped,
                    land: land.map(Box::new),
                })
            }
            Err(e) => {
                match (e.delivery(), e.http_status()) {
                    (Delivery::Foreign, Some(404 | 405)) => {
                        self.submit_path().refused(std::time::Instant::now())
                    }
                    (Delivery::Leep, _) => self.submit_path().answered(),
                    _ => {}
                }
                match after_submit(&e, id) {
                    AfterSubmit::Landing(stored) => {
                        keep(stored);
                        Ok(Submitted::Stored {
                            id,
                            stopped: false,
                            land: Some(Box::new(Err(e))),
                        })
                    }
                    AfterSubmit::Separately { reached } => Ok(Submitted::Separately {
                        may_have_landed: may_have_landed && reached,
                    }),
                    AfterSubmit::Final => Err(e),
                }
            }
        }
    }

    /// `GET /v1/changesets/{id}` for `leep config server`'s probe of an
    /// address not yet trusted: nothing it chooses is kept or shown. Its
    /// version and features headers are not read (`skew::observe` is not
    /// called), and a failure is told in this client's own words: the HTTP
    /// status, no answer, the host of a redirect elsewhere, or an answer
    /// that is not a Leep changeset; never the answer's text.
    pub fn probe_changeset(&self, id: &ChangesetId) -> std::result::Result<ChangesetInfo, String> {
        self.usable().map_err(|e| e.to_string())?;
        let req = self.named(self.http.get(self.url(&format!("/v1/changesets/{id}"))));
        let (http, built) = req.build_split();
        let built = built.map_err(|_| "the request could not be built".to_string())?;
        self.guard(&built).map_err(|e| e.to_string())?;
        let resp = match http.execute(built) {
            Ok(r) => r,
            Err(e) => {
                return Err(match crate::redirect::elsewhere_host(&e) {
                    Some(host) => format!("it answered with a redirect to {host}"),
                    None if e.is_timeout() => "it did not answer in time".into(),
                    None => "no answer (the connection failed)".into(),
                })
            }
        };
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("it answered HTTP {}", status.as_u16()));
        }
        read_json::<ChangesetInfo>(resp)
            .map_err(|_| "it did not answer as a Leep server with this base".to_string())
    }

    pub fn get_changeset(&self, id: &ChangesetId) -> Result<ChangesetInfo> {
        self.json(self.http.get(self.url(&format!("/v1/changesets/{id}"))))
    }

    /// [`Client::get_changeset`] of a full id or of a revision the server
    /// resolves (ADR 0082). A server from before that answers 400 for
    /// anything but a full id.
    pub fn get_changeset_at(&self, head: &str) -> Result<ChangesetInfo> {
        if dot_segment(head, true) {
            return Err(no_such_revision(head));
        }
        self.json(
            self.http
                .get(self.url(&format!("/v1/changesets/{}", enc_segment(head)))),
        )
    }

    /// Attest to a changeset with an already-signed request.
    pub fn add_signature(
        &self,
        id: &ChangesetId,
        req: &AddSignatureRequest,
    ) -> Result<AddSignatureResponse> {
        crate::changes::after(
            self.json(
                self.http
                    .post(self.url(&format!("/v1/changesets/{id}/signatures")))
                    .json(req),
            ),
        )
    }

    pub fn signatures(&self, id: &ChangesetId) -> Result<SignaturesResponse> {
        self.json(
            self.http
                .get(self.url(&format!("/v1/changesets/{id}/signatures"))),
        )
    }

    /// Record the caller's verdict; the server names the reviewer from the token.
    pub fn add_review(
        &self,
        id: &ChangesetId,
        req: &AddReviewRequest,
    ) -> Result<AddReviewResponse> {
        crate::changes::after(
            self.json(
                self.http
                    .post(self.url(&format!("/v1/changesets/{id}/reviews")))
                    .json(req),
            ),
        )
    }

    pub fn reviews(&self, id: &ChangesetId) -> Result<ReviewsResponse> {
        self.json(
            self.http
                .get(self.url(&format!("/v1/changesets/{id}/reviews"))),
        )
    }

    pub fn review_status(
        &self,
        id: &ChangesetId,
        target_ref: &str,
    ) -> Result<ReviewStatusResponse> {
        self.json(
            self.http
                .get(self.url(&format!("/v1/changesets/{id}/review-status")))
                .query(&[("ref", target_ref)]),
        )
    }

    /// [`Client::review_status`] asked once, within `timeout`, without the
    /// retries: for wording around a result already reached.
    pub fn review_status_once(
        &self,
        id: &ChangesetId,
        target_ref: &str,
        timeout: Duration,
    ) -> Result<ReviewStatusResponse> {
        let req = self
            .http
            .get(self.url(&format!("/v1/changesets/{id}/review-status")))
            .query(&[("ref", target_ref)]);
        self.json_once(req, timeout)
    }

    /// `POST /v1/changesets/{id}/checks` (ADR 0091): the poster is the token.
    pub fn post_check(
        &self,
        id: &ChangesetId,
        req: &PostCheckRequest,
    ) -> Result<PostCheckResponse> {
        crate::changes::after(
            self.json(
                self.http
                    .post(self.url(&format!("/v1/changesets/{id}/checks")))
                    .json(req),
            ),
        )
    }

    pub fn checks(&self, id: &ChangesetId) -> Result<ChecksResponse> {
        self.checks_for(id, None)
    }

    /// `GET /v1/changesets/{id}/checks?ref=r`: the results, and with `ref`
    /// the checks the server requires for that ref and the missing ones.
    pub fn checks_for(&self, id: &ChangesetId, target_ref: Option<&str>) -> Result<ChecksResponse> {
        let mut req = self
            .http
            .get(self.url(&format!("/v1/changesets/{id}/checks")));
        if let Some(r) = target_ref {
            req = req.query(&[("ref", r)]);
        }
        self.json(req)
    }

    /// `GET /v1/refs/{name}/checks`: head, known-good ref and red state.
    pub fn ref_checks(&self, name: &str) -> Result<RefChecksResponse> {
        if dot_segment(name, false) {
            return Err(no_such_ref(name));
        }
        self.json(
            self.http
                .get(self.url(&format!("/v1/refs/{}/checks", enc(name)))),
        )
    }

    /// `GET /v1/refs/{name}/overlaps` (ADR 0140): the open review refs that
    /// change files `name` changes, sent once within `timeout` like
    /// [`Client::diff_page_once`]. Only for a server whose features name
    /// [`leep_core::api::FEATURE_REVIEW_OVERLAPS`]: an older one answers
    /// it as a missing ref of that whole name.
    pub fn review_overlaps_once(
        &self,
        name: &str,
        timeout: Duration,
    ) -> Result<leep_core::api::ReviewOverlapsResponse> {
        if dot_segment(name, false) {
            return Err(no_such_ref(name));
        }
        let req = self
            .http
            .get(self.url(&format!("/v1/refs/{}/overlaps", enc(name))));
        self.json_once(req, timeout)
    }

    /// `GET /v1/review-refs?path=p` (ADR 0140): the open review refs that
    /// change `path`, at most `limit`, sent once within `timeout`. Only for a
    /// server whose features name [`leep_core::api::FEATURE_REVIEW_REFS`].
    pub fn review_refs_once(
        &self,
        path: &str,
        limit: usize,
        timeout: Duration,
    ) -> Result<leep_core::api::ReviewRefsResponse> {
        let req = self
            .http
            .get(self.url("/v1/review-refs"))
            .query(&[("path", path.to_string()), ("limit", limit.to_string())]);
        self.json_once(req, timeout)
    }

    /// `GET /v1/refs/{name}/culprits`: the suspects, the lands in the range
    /// from `good` (default: the known-good ref) to `bad` (default: the head).
    pub fn culprits(
        &self,
        name: &str,
        bad: Option<&ChangesetId>,
        good: Option<&ChangesetId>,
        before: Option<u64>,
        limit: Option<usize>,
    ) -> Result<CulpritsResponse> {
        let mut query = Vec::new();
        if let Some(b) = before {
            query.push(("before", b.to_string()));
        }
        if let Some(l) = limit {
            query.push(("limit", l.to_string()));
        }
        if let Some(b) = bad {
            query.push(("bad", b.to_string()));
        }
        if let Some(g) = good {
            query.push(("good", g.to_string()));
        }
        if dot_segment(name, false) {
            return Err(no_such_ref(name));
        }
        self.json(
            self.http
                .get(self.url(&format!("/v1/refs/{}/culprits", enc(name))))
                .query(&query),
        )
    }

    /// `POST /v1/review-requests` (ADR 0086).
    pub fn request_review(&self, req: &CreateReviewRequest) -> Result<CreateReviewRequestResponse> {
        crate::changes::after(self.json(self.http.post(self.url("/v1/review-requests")).json(req)))
    }

    /// `GET /v1/review-requests` with `query` as its filters.
    pub fn review_requests(&self, query: &[(&str, String)]) -> Result<ReviewRequestsResponse> {
        let r: ReviewRequestsResponse =
            self.json(self.http.get(self.url("/v1/review-requests")).query(query))?;
        self.list_items(
            leep_core::api::REVIEW_REQUEST_NOTICE,
            r.requests.iter().map(|e| e.request.id),
        );
        Ok(r)
    }

    /// `GET /v1/review-requests/{id}`.
    pub fn review_request(&self, id: u64) -> Result<ReviewRequestEntry> {
        let r: ReviewRequestEntry = self.json(
            self.http
                .get(self.url(&format!("/v1/review-requests/{id}"))),
        )?;
        self.list_items(leep_core::api::REVIEW_REQUEST_NOTICE, [id]);
        Ok(r)
    }

    pub fn withdraw_review_request(&self, id: u64) -> Result<ReviewRequestEntry> {
        crate::changes::after(
            self.json(
                self.http
                    .post(self.url(&format!("/v1/review-requests/{id}/withdraw")))
                    .json(&serde_json::json!({})),
            ),
        )
    }

    /// `POST /v1/sessions` (ADR 0095).
    pub fn declare_session(&self, req: &DeclareSessionRequest) -> Result<DeclareSessionResponse> {
        let r: DeclareSessionResponse =
            self.json(self.http.post(self.url("/v1/sessions")).json(req))?;
        self.gather(r.notices.clone());
        Ok(r)
    }

    /// `GET /v1/sessions` with `query` as its filters.
    pub fn sessions(&self, query: &[(&str, String)]) -> Result<SessionsResponse> {
        let r: SessionsResponse =
            self.json(self.http.get(self.url("/v1/sessions")).query(query))?;
        self.gather(r.notices.clone());
        Ok(r)
    }

    /// `GET /v1/notices`: the notices for this client's session now
    /// (ADR 0096), also gathered for [`Client::take_notices`].
    /// Asks for the notices addressed to the caller too (review requests
    /// naming it, notes on its session's paths); an older server ignores
    /// the parameter.
    pub fn notices_now(&self) -> Result<NoticesResponse> {
        let req = self.notices_request()?.timeout(NOTICE_TIMEOUT);
        let r: NoticesResponse = self.json(req)?;
        self.gather(r.notices.clone());
        Ok(r)
    }

    /// [`Client::notices_now`] sent once and given up after `within`, for
    /// a command whose server questions share one limit and one wait on a
    /// busy server (`status`).
    pub fn notices_within(&self, within: Duration) -> Result<NoticesResponse> {
        let req = self.notices_request()?;
        let r: NoticesResponse = self.json_once(req, within)?;
        self.gather(r.notices.clone());
        Ok(r)
    }

    fn notices_request(&self) -> Result<RequestBuilder> {
        self.notices_asked
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.skip_if_refused()?;
        Ok(self
            .http
            .get(self.url("/v1/notices"))
            .query(&[(leep_core::api::ADDRESSED_PARAM, "true")]))
    }

    /// `GET /v1/events` (ADR 0099) with `query` (`after`, `session`,
    /// `paths`, `kinds`), waiting up to `wait` on the server. A 410 is an
    /// answer, not an error: the cursor expired and the caller resyncs.
    pub fn events(&self, query: &[(&str, String)], wait: Duration) -> Result<EventsRead> {
        self.usable()?;
        let mut query = query.to_vec();
        if !wait.is_zero() {
            query.push(("wait", wait_param(wait)));
        }
        let req = self
            .named(self.http.get(self.url("/v1/events")).query(&query))
            .timeout(wait + NOTICE_TIMEOUT);
        let resp = self.send_once(req)?;
        match resp.status() {
            StatusCode::OK => Ok(EventsRead::Page(self.answer_json(resp, true)?)),
            StatusCode::GONE => Ok(EventsRead::Expired(self.answer_json(resp, true)?)),
            _ => Err(self.error_from(resp)),
        }
    }

    /// `POST /v1/context` (ADR 0097): a context pack for a task.
    pub fn context(&self, req: &ContextRequest) -> Result<ContextPack> {
        self.json(self.http.post(self.url("/v1/context")).json(req))
    }

    /// `GET /v1/sessions/{id}/overlaps`.
    pub fn session_overlaps(&self, id: u64) -> Result<OverlapsResponse> {
        let r: OverlapsResponse = self.json(
            self.http
                .get(self.url(&format!("/v1/sessions/{id}/overlaps"))),
        )?;
        // Listed in full by the caller: no notice repeats one of them.
        let mut focus = self.focus.lock().unwrap();
        focus.listed.extend(r.overlaps.iter().cloned());
        Ok(r)
    }

    /// `GET /v1/sessions/{id}`.
    pub fn session_entry(&self, id: u64) -> Result<SessionEntry> {
        self.json(self.http.get(self.url(&format!("/v1/sessions/{id}"))))
    }

    /// `DELETE /v1/sessions/{id}`: end it as abandoned.
    pub fn end_session(&self, id: u64) -> Result<SessionEntry> {
        self.json(self.http.delete(self.url(&format!("/v1/sessions/{id}"))))
    }

    /// `POST /v1/notes` (ADR 0098).
    pub fn add_note(&self, req: &AddNoteRequest) -> Result<NoteEntry> {
        crate::changes::after(self.json(self.http.post(self.url("/v1/notes")).json(req)))
    }

    /// `GET /v1/notes` with `query` as its filters.
    pub fn notes(&self, query: &[(&str, String)]) -> Result<NotesResponse> {
        let r: NotesResponse = self.json(self.http.get(self.url("/v1/notes")).query(query))?;
        self.list_items(leep_core::api::NOTE_NOTICE, r.notes.iter().map(|n| n.id));
        Ok(r)
    }

    /// `GET /v1/notes` for the open notes on any of `paths` (at most 100),
    /// staleness judged at `judged`, in one try within `within`: for
    /// `leep status`, which shows nothing when this fails. A server from
    /// before repeated paths refuses two or more with a 400. Not taken as
    /// read: status shows only a count.
    pub fn notes_on(
        &self,
        paths: &[String],
        judged: Option<&str>,
        within: Duration,
    ) -> Result<NotesResponse> {
        self.skip_if_refused()?;
        let mut query: Vec<(&str, &str)> = paths.iter().map(|p| ("path", p.as_str())).collect();
        query.push(("limit", "100"));
        if let Some(j) = judged {
            query.push(("ref", j));
        }
        let req = self
            .named(self.http.get(self.url("/v1/notes")).query(&query))
            .timeout(within);
        let resp = self.send_once(req)?;
        if !resp.status().is_success() {
            return Err(self.error_from(resp));
        }
        self.answer_json(resp, true)
    }

    /// `GET /v1/notes/{id}`.
    pub fn note(&self, id: u64) -> Result<NoteEntry> {
        let r: NoteEntry = self.json(self.http.get(self.url(&format!("/v1/notes/{id}"))))?;
        self.list_items(leep_core::api::NOTE_NOTICE, [id]);
        Ok(r)
    }

    /// `GET /v1/notes/{id}?ref=`: staleness judged at `judged` (a ref, or
    /// a changeset id since ADR 0115).
    pub fn note_at(&self, id: u64, judged: &str) -> Result<NoteEntry> {
        self.json(
            self.http
                .get(self.url(&format!("/v1/notes/{id}")))
                .query(&[("ref", judged)]),
        )
    }

    /// `DELETE /v1/notes/{id}`: retract it.
    pub fn retract_note(&self, id: u64) -> Result<NoteEntry> {
        crate::changes::after(self.json(self.http.delete(self.url(&format!("/v1/notes/{id}")))))
    }

    /// `POST /v1/notes/{id}/report`.
    pub fn report_note(&self, id: u64) -> Result<ReportNoteResponse> {
        crate::changes::after(
            self.json(
                self.http
                    .post(self.url(&format!("/v1/notes/{id}/report")))
                    .json(&serde_json::json!({})),
            ),
        )
    }

    /// `POST /v1/notes/{id}/endorse`: a human owner vouches for it.
    pub fn endorse_note(&self, id: u64) -> Result<NoteEntry> {
        crate::changes::after(
            self.json(
                self.http
                    .post(self.url(&format!("/v1/notes/{id}/endorse")))
                    .json(&serde_json::json!({})),
            ),
        )
    }

    pub fn whoami(&self) -> Result<WhoAmIResponse> {
        self.json(self.http.get(self.url("/v1/whoami")))
    }

    /// `GET /v1/whoami`, read with the delegated-identity fields
    /// (lineage, grants, expiry; ADR 0112) when the server sends them.
    pub fn identity(&self) -> Result<crate::commands::agent::Identity> {
        self.json(self.http.get(self.url("/v1/whoami")))
    }

    /// `POST /v1/agents`: make a child identity; its token is in the
    /// answer, once (ADR 0112).
    pub fn spawn_agent(
        &self,
        req: &crate::commands::agent::SpawnRequest,
    ) -> Result<leep_core::api::SpawnAgentResponse> {
        crate::changes::after(self.json(self.http.post(self.url("/v1/agents")).json(req)))
    }

    /// `GET /v1/agents`: the caller's descendants.
    pub fn agents(&self) -> Result<crate::commands::agent::AgentsResponse> {
        self.json(self.http.get(self.url("/v1/agents")))
    }

    /// `DELETE /v1/agents/{name}`: revoke `name` and its descendants.
    pub fn revoke_agent(&self, name: &str) -> Result<crate::commands::agent::Revoked> {
        if dot_segment(name, true) {
            return Err(CliError::not_found(format!("no such agent: {name:?}")));
        }
        crate::changes::after(
            self.json(
                self.http
                    .delete(self.url(&format!("/v1/agents/{}", enc_segment(name)))),
            ),
        )
    }

    pub fn refs(&self) -> Result<RefsResponse> {
        self.json(self.http.get(self.url("/v1/refs")))
    }

    pub fn get_ref(&self, name: &str) -> Result<RefResponse> {
        if dot_segment(name, false) {
            return Ok(no_ref(name));
        }
        self.json(self.http.get(self.url(&format!("/v1/refs/{}", enc(name)))))
    }

    /// [`Client::get_ref`] asked once, within `timeout`: for a check that
    /// only filters what is printed and must not hold a command up.
    pub fn get_ref_once(&self, name: &str, timeout: Duration) -> Result<RefResponse> {
        if dot_segment(name, false) {
            return Ok(no_ref(name));
        }
        let req = self.http.get(self.url(&format!("/v1/refs/{}", enc(name))));
        self.json_once(req, timeout)
    }

    /// Ref log entries, newest first; `name = None` covers every ref and
    /// `before` returns entries with a smaller `seq`.
    pub fn ref_log(
        &self,
        name: Option<&str>,
        before: Option<u64>,
        limit: usize,
    ) -> Result<RefLogResponse> {
        self.ref_log_page(name, before, None, limit)
    }

    /// [`Client::ref_log`] that can also resume from a page's `next` cursor
    /// (`after`); the server refuses `before` and `after` together.
    pub fn ref_log_page(
        &self,
        name: Option<&str>,
        before: Option<u64>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<RefLogResponse> {
        if let Some(n) = name.filter(|n| dot_segment(n, false)) {
            return Err(no_such_ref(n));
        }
        let url = match name {
            Some(n) => self.url(&format!("/v1/reflog/{}", enc(n))),
            None => self.url("/v1/reflog"),
        };
        let mut query = vec![("limit", limit.to_string())];
        if let Some(b) = before {
            query.push(("before", b.to_string()));
        }
        if let Some(a) = after {
            query.push(("after", a.to_string()));
        }
        self.json(self.http.get(url).query(&query))
    }

    /// Compare-and-swap a ref. A lost race (409) is `ok: false`, not an error.
    pub fn cas_ref(&self, name: &str, req: &CasRefRequest) -> Result<CasRefResponse> {
        if dot_segment(name, false) {
            return Err(CliError::user(format!(
                "ref name {name:?}: a part of it is `.` or `..`"
            )));
        }
        let mut req = self.named(
            self.http
                .post(self.url(&format!("/v1/refs/{}", enc(name))))
                .json(req),
        );
        let mut room = RoomWait::default();
        loop {
            let again = req.try_clone();
            let sent = std::time::Instant::now();
            let resp = self.send_once(req)?;
            let sent = Sent {
                bytes: 0,
                took: sent.elapsed(),
            };
            if resp.status().is_success() || resp.status() == StatusCode::CONFLICT {
                let r: CasRefResponse = self.answer_json(resp, false)?;
                if r.ok {
                    crate::changes::changed();
                }
                return Ok(r);
            }
            match again {
                Some(next) if self.wait_for_room(&resp, sent, &mut room) => req = next,
                _ => return Err(self.no_room_error(resp, room)),
            }
        }
    }

    /// `POST /v1/refs/{name}/rebase-onto` (ADR 0062): replay the ref's
    /// unpushed stack onto `onto` and move the ref once. A stale
    /// `expected_base` is a 409, reported as a `Conflict` error.
    pub fn rebase_onto(&self, name: &str, req: &RebaseOntoRequest) -> Result<RebaseOntoResponse> {
        if dot_segment(name, false) {
            return Err(no_such_ref(name));
        }
        crate::changes::after(
            self.json(
                self.http
                    .post(self.url(&format!("/v1/refs/{}/rebase-onto", enc(name))))
                    .json(req),
            ),
        )
    }

    pub fn resolve(&self, rev: &str) -> Result<ChangesetId> {
        if dot_segment(rev, false) {
            return Err(no_such_revision(rev));
        }
        let r: ResolveResponse = self.json(
            self.http
                .get(self.url(&format!("/v1/resolve/{}", enc(rev)))),
        )?;
        Ok(r.id)
    }

    /// A ref, tag or full id, optionally with `~N` / `^N` suffixes, which
    /// the server walks (ADR 0064); else a short id of 4 or more hex digits
    /// (ADR 0035), with or without suffixes. A ref wins over a short id that
    /// spells the same. Also says how the revision was read.
    pub fn resolve_rev(&self, rev: &str) -> Result<(ChangesetId, RevVia)> {
        let (base, suffix) = leep_core::revision::split(rev);
        let missing = match self.resolve(rev) {
            Ok(id) if !suffix.is_empty() => return Ok((id, RevVia::Suffix)),
            Ok(id) if id.to_string() == rev.to_ascii_lowercase() => return Ok((id, RevVia::Id)),
            Ok(id) => return Ok((id, RevVia::Ref)),
            Err(e) if e.kind() == ErrorKind::NotFound => e,
            Err(e) => return Err(e),
        };
        if !leep_core::prefix::looks_like_prefix(base) {
            return Err(missing);
        }
        // With a suffix, the miss may be the walk (past a root) rather than
        // the base: a base the server knows keeps that answer.
        if !suffix.is_empty() && self.resolve(base).is_ok() {
            return Err(missing);
        }
        let id = match self.resolve_prefix(base) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(missing),
            other => other?,
        };
        if suffix.is_empty() {
            return Ok((id, RevVia::Prefix));
        }
        Ok((self.resolve(&format!("{id}{suffix}"))?, RevVia::Suffix))
    }

    /// The one changeset whose id starts with `prefix`. Several matches are
    /// an `Ambiguous` error carrying the candidates (ADR 0035).
    pub fn resolve_prefix(&self, prefix: &str) -> Result<ChangesetId> {
        if dot_segment(prefix, false) {
            return Err(no_such_revision(prefix));
        }
        let r: ResolvePrefixResponse = self.json(
            self.http
                .get(self.url(&format!("/v1/resolve-prefix/{}", enc(prefix)))),
        )?;
        Ok(r.id)
    }

    pub fn tree(&self, id: &ChangesetId, path: &str) -> Result<TreeResponse> {
        self.json(
            self.http
                .get(self.url(&format!("/v1/tree/{id}")))
                .query(&[("path", path)]),
        )
    }

    /// Recursive listing; an empty `prefix` lists the whole repository.
    /// Fetched in pages of [`MAX_PATHS_LIMIT`] paths, so no one answer is
    /// unbounded; a server without paging answers everything at once.
    pub fn files(&self, id: &ChangesetId, prefix: &str) -> Result<FilesResponse> {
        let pages = all_pages(
            |limit, after| self.files_page(id, prefix, limit, after),
            |p| p.next.clone(),
        )?;
        let files = pages.into_iter().flat_map(|p| p.files).collect();
        Ok(FilesResponse { files, next: None })
    }

    /// One page of [`Client::files`]: at most `limit` files after the
    /// previous page's `next` cursor (`after`).
    pub fn files_page(
        &self,
        id: &ChangesetId,
        prefix: &str,
        limit: Option<usize>,
        after: Option<&str>,
    ) -> Result<FilesResponse> {
        let mut query: Vec<(&str, String)> = Vec::new();
        if !prefix.is_empty() {
            query.push(("prefix", prefix.to_string()));
        }
        query.extend(page_params(limit, after));
        self.json(
            self.http
                .get(self.url(&format!("/v1/files/{id}")))
                .query(&query),
        )
    }

    /// File bytes plus the `x-leep-kind` header, if the server sent one.
    pub fn file(&self, id: &ChangesetId, path: &str) -> Result<(Vec<u8>, Option<FileKind>)> {
        let resp = self.send(
            self.http
                .get(self.url(&format!("/v1/file/{id}")))
                .query(&[("path", path)]),
        )?;
        let kind = resp
            .headers()
            .get("x-leep-kind")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| serde_json::from_value(serde_json::Value::String(s.to_string())).ok());
        let bytes = resp.bytes().map_err(|e| {
            CliError::server(format!(
                "download failed: {}",
                leep_core::redact::text(&e.to_string())
            ))
        })?;
        Ok((bytes.to_vec(), kind))
    }

    /// [`Client::file`] of a file read whole into memory, refused unread when
    /// the server says it is larger than `max` bytes and cut off past `max`
    /// when it does not say: `None` for such a file.
    pub fn file_within(&self, id: &ChangesetId, path: &str, max: usize) -> Result<Option<Vec<u8>>> {
        Ok(self
            .file_quick(id, path, max, None)?
            .map(|(bytes, _)| bytes))
    }

    /// [`Client::file_within`], with the kind the server names; with
    /// `within`, asked once, as [`Client::notes_on`] is, and given up after
    /// that long.
    pub fn file_quick(
        &self,
        id: &ChangesetId,
        path: &str,
        max: usize,
        within: Option<Duration>,
    ) -> Result<Option<(Vec<u8>, Option<FileKind>)>> {
        use std::io::Read;
        let req = self
            .http
            .get(self.url(&format!("/v1/file/{id}")))
            .query(&[("path", path)]);
        let resp = match within {
            None => self.send(req)?,
            Some(t) => {
                self.skip_if_refused()?;
                let resp = self.send_once(self.named(req).timeout(t))?;
                if !resp.status().is_success() {
                    return Err(self.error_from(resp));
                }
                resp
            }
        };
        if resp.content_length().is_some_and(|n| n > max as u64) {
            return Ok(None);
        }
        let kind = resp
            .headers()
            .get("x-leep-kind")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| serde_json::from_value(serde_json::Value::String(s.to_string())).ok());
        let mut bytes = Vec::new();
        resp.take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                CliError::server(format!(
                    "download failed: {}",
                    leep_core::redact::text(&e.to_string())
                ))
            })?;
        Ok((bytes.len() <= max).then_some((bytes, kind)))
    }

    pub fn log(&self, id: &ChangesetId, q: &LogQuery) -> Result<LogResponse> {
        Ok(self.log_at(&id.to_string(), q)?.0)
    }

    /// [`Client::log`] of a full id or of a revision the server resolves
    /// (ADR 0082), with the id it resolved to if it says. A server from
    /// before that answers 400 for anything but a full id.
    pub fn log_at(&self, head: &str, q: &LogQuery) -> Result<(LogResponse, Option<ChangesetId>)> {
        self.log_page_at(head, q, false)
    }

    /// [`Client::log`] without each changeset's changed paths, which a
    /// listing does not show and which make most of a full log's bytes.
    pub fn log_summary(&self, id: &ChangesetId, q: &LogQuery) -> Result<LogSummaryResponse> {
        Ok(self.log_summary_at(&id.to_string(), q)?.0)
    }

    /// [`Client::log_summary`] of a revision, as [`Client::log_at`].
    pub fn log_summary_at(
        &self,
        head: &str,
        q: &LogQuery,
    ) -> Result<(LogSummaryResponse, Option<ChangesetId>)> {
        let (any, id): (AnyLog, _) = self.log_page_at(head, q, true)?;
        Ok((any.into(), id))
    }

    fn log_page_at<T: DeserializeOwned>(
        &self,
        head: &str,
        q: &LogQuery,
        summary: bool,
    ) -> Result<(T, Option<ChangesetId>)> {
        if dot_segment(head, true) {
            return Err(no_such_revision(head));
        }
        let params = q.params_for(summary);
        let mut id = None;
        let mut index = self.new_index_wait();
        let log = self.whole_json(true, true, || {
            let make = || {
                self.http
                    .get(self.url(&format!("/v1/log/{}", enc_segment(head))))
                    .query(&params)
            };
            let resp = self.indexed_send(make, &mut index)?;
            id = resolved_of(&resp);
            Ok(resp)
        })?;
        Ok((log, id))
    }

    /// Up to `want` log entries, following page cursors past the server's
    /// per-request cap. `next` is set if the log goes on. A server without
    /// cursors answers one page.
    pub fn log_all(&self, id: &ChangesetId, q: &LogQuery, want: usize) -> Result<LogResponse> {
        Ok(self.log_all_at(&id.to_string(), q, want)?.0)
    }

    /// [`Client::log_all`] of a revision, as [`Client::log_at`].
    pub fn log_all_at(
        &self,
        head: &str,
        q: &LogQuery,
        want: usize,
    ) -> Result<(LogResponse, Option<ChangesetId>)> {
        let ((entries, next, answered_at, behind), id) = pages(head, q, want, |head, q| {
            let (p, id) = self.log_at(head, q)?;
            Ok(((p.entries, p.next, p.answered_at, p.behind), id))
        })?;
        let resp = LogResponse {
            entries,
            next,
            answered_at,
            behind,
        };
        Ok((resp, id))
    }

    /// [`Client::log_all`] with summary entries.
    pub fn log_summary_all(
        &self,
        id: &ChangesetId,
        q: &LogQuery,
        want: usize,
    ) -> Result<LogSummaryResponse> {
        Ok(self.log_summary_all_at(&id.to_string(), q, want)?.0)
    }

    /// [`Client::log_summary_all`] of a revision, as [`Client::log_at`].
    pub fn log_summary_all_at(
        &self,
        head: &str,
        q: &LogQuery,
        want: usize,
    ) -> Result<(LogSummaryResponse, Option<ChangesetId>)> {
        let ((entries, next, answered_at, behind), id) = pages(head, q, want, |head, q| {
            let (p, id) = self.log_summary_at(head, q)?;
            Ok(((p.entries, p.next, p.answered_at, p.behind), id))
        })?;
        let resp = LogSummaryResponse {
            entries,
            next,
            answered_at,
            behind,
        };
        Ok((resp, id))
    }

    /// Newest change to a file or directory, from the server's path index.
    pub fn last_change(&self, id: &ChangesetId, path: &str) -> Result<LastChangeResponse> {
        self.indexed(|| {
            self.http
                .get(self.url(&format!("/v1/last-change/{id}")))
                .query(&[("path", path)])
        })
    }

    pub fn provenance(
        &self,
        id: &ChangesetId,
        path: Option<&str>,
        limit: Option<u32>,
    ) -> Result<ProvenanceResponse> {
        let mut req = self.http.get(self.url(&format!("/v1/provenance/{id}")));
        if let Some(p) = path {
            req = req.query(&[("path", p)]);
        }
        if let Some(n) = limit {
            req = req.query(&[("limit", n.to_string())]);
        }
        self.json(req)
    }

    pub fn search(&self, id: &ChangesetId, q: &SearchQuery) -> Result<SearchResponse> {
        self.indexed(|| {
            self.http
                .get(self.url(&format!("/v1/search/{id}")))
                .query(&q.params())
        })
    }

    /// Up to `want` matches, following page cursors past the server's
    /// per-request cap. Stats add up over the pages; `truncated` and `next`
    /// are the last page's.
    pub fn search_all(
        &self,
        id: &ChangesetId,
        q: &SearchQuery,
        want: usize,
    ) -> Result<SearchResponse> {
        let mut q = q.clone();
        let mut out = SearchResponse::default();
        loop {
            let left = want - out.matches.len();
            q.limit = Some(left.min(SEARCH_PAGE as usize) as u32);
            let page = self.search(id, &q)?;
            out.matches.extend(page.matches);
            add_stats(&mut out.stats, &page.stats);
            out.truncated = page.truncated;
            out.next = page.next;
            if out.answered_at.is_none() {
                out.answered_at = page.answered_at;
                out.behind = page.behind;
            }
            if out.matches.len() >= want || out.next.is_none() {
                return Ok(out);
            }
            moved_on(q.after.as_deref(), out.next.as_deref())?;
            q.after = out.next.clone();
        }
    }

    /// The whole diff, fetched in pages like [`Client::files`].
    pub fn diff(
        &self,
        from: Option<&ChangesetId>,
        to: &ChangesetId,
        prefix: Option<&str>,
    ) -> Result<DiffResponse> {
        self.diff_all(from, to, prefix)
    }

    /// [`Client::diff`] asking the server to detect renames. `threshold` is
    /// 0 to 100; `None` leaves the server's default of 50.
    ///
    /// One request without `limit`, not pages: pairing needs the whole
    /// diff, so the server walks and pairs all of it for every page, and
    /// paging a large diff would repeat that work once per page.
    /// [`Client::diff_page`] still pages it for a caller that wants one
    /// page at a time.
    pub fn diff_renames(
        &self,
        from: Option<&ChangesetId>,
        to: &ChangesetId,
        prefix: Option<&str>,
        threshold: Option<u8>,
    ) -> Result<DiffResponse> {
        self.diff_page(from, to, prefix, Some(threshold), None, None)
    }

    /// Every page of a diff without renames.
    fn diff_all(
        &self,
        from: Option<&ChangesetId>,
        to: &ChangesetId,
        prefix: Option<&str>,
    ) -> Result<DiffResponse> {
        let pages = all_pages(
            |limit, after| self.diff_page(from, to, prefix, None, limit, after),
            |p| p.next.clone(),
        )?;
        Ok(DiffResponse {
            entries: pages.into_iter().flat_map(|p| p.entries).collect(),
            renames: Vec::new(),
            renames_truncated: false,
            next: None,
        })
    }

    /// One page of a diff: at most `limit` entries after the previous
    /// page's `next` cursor (`after`). `renames` is `None` for none, or
    /// `Some(threshold)` as in [`Client::diff_renames`].
    pub fn diff_page(
        &self,
        from: Option<&ChangesetId>,
        to: &ChangesetId,
        prefix: Option<&str>,
        renames: Option<Option<u8>>,
        limit: Option<usize>,
        after: Option<&str>,
    ) -> Result<DiffResponse> {
        let mut query: Vec<(&str, String)> = vec![("to", to.to_string())];
        if let Some(threshold) = renames {
            query.push(("renames", "true".into()));
            if let Some(t) = threshold {
                query.push(("rename_threshold", t.to_string()));
            }
        }
        if let Some(f) = from {
            query.push(("from", f.to_string()));
        }
        if let Some(p) = prefix {
            query.push(("prefix", p.to_string()));
        }
        query.extend(page_params(limit, after));
        self.json(self.http.get(self.url("/v1/diff")).query(&query))
    }

    /// One page of the diff from `from` to `to`, sent once within
    /// `timeout`: no retry and no wait for an index, and any status but
    /// 200 an error. For a caller with a fallback that costs less than
    /// waiting (`materialize::target_files`).
    pub fn diff_page_once(
        &self,
        from: &ChangesetId,
        to: &ChangesetId,
        limit: usize,
        timeout: Duration,
    ) -> Result<DiffResponse> {
        let query = [
            ("to", to.to_string()),
            ("from", from.to_string()),
            ("limit", limit.to_string()),
        ];
        let req = self.http.get(self.url("/v1/diff")).query(&query);
        self.json_once(req, timeout)
    }

    /// The first entry of `id`'s log, summary or full as the server sends
    /// it, sent once within `timeout` like [`Client::diff_page_once`].
    pub fn log_head_once(
        &self,
        id: &ChangesetId,
        timeout: Duration,
    ) -> Result<Option<LogSummaryEntry>> {
        let req = self
            .http
            .get(self.url(&format!("/v1/log/{id}")))
            .query(&[("limit", "1"), ("fields", "summary")]);
        let log: AnyLog = self.json_once(req, timeout)?;
        Ok(LogSummaryResponse::from(log).entries.into_iter().next())
    }

    /// One page of `id`'s summary log (all parents, newest first by
    /// generation), from the cursor `after` when given, sent once within
    /// `timeout` like [`Client::diff_page_once`]. A server from before
    /// `fields=summary` sends full entries, which are projected.
    pub fn log_summary_once(
        &self,
        id: &ChangesetId,
        limit: usize,
        after: Option<&str>,
        timeout: Duration,
    ) -> Result<LogSummaryResponse> {
        let mut query = vec![("limit", limit.to_string()), ("fields", "summary".into())];
        if let Some(a) = after {
            query.push(("after", a.to_string()));
        }
        let req = self
            .http
            .get(self.url(&format!("/v1/log/{id}")))
            .query(&query);
        let log: AnyLog = self.json_once(req, timeout)?;
        Ok(log.into())
    }

    fn json_once<T: DeserializeOwned>(&self, req: RequestBuilder, timeout: Duration) -> Result<T> {
        let resp = self.send_once(self.named(req.timeout(timeout)))?;
        // As in `send`: the server's version and features (ADR 0120).
        crate::skew::observe(resp.headers());
        if !resp.status().is_success() {
            return Err(self.error_from(resp));
        }
        self.answer_json(resp, true)
    }

    pub fn blame(&self, id: &ChangesetId, path: &str) -> Result<BlameResponse> {
        self.indexed(|| {
            self.http
                .get(self.url(&format!("/v1/blame/{id}")))
                .query(&[("path", path)])
        })
    }

    /// `GET /v1/log/{id}/lines` (ADR 0144): one page of the history of lines
    /// `start..=end` of `path`. Only for a server whose features name
    /// [`leep_core::api::FEATURE_LINE_LOG`].
    pub fn log_lines(
        &self,
        id: &ChangesetId,
        path: &str,
        (start, end): (u32, u32),
        limit: usize,
        after: Option<&str>,
    ) -> Result<leep_core::api::LineLogResponse> {
        let mut q = vec![
            ("path", path.to_string()),
            ("start", start.to_string()),
            ("end", end.to_string()),
            ("limit", limit.to_string()),
        ];
        if let Some(a) = after {
            q.push(("after", a.to_string()));
        }
        self.indexed(|| {
            self.http
                .get(self.url(&format!("/v1/log/{id}/lines")))
                .query(&q)
        })
    }

    pub fn merge_base(&self, a: &ChangesetId, b: &ChangesetId) -> Result<MergeBaseResponse> {
        self.json(
            self.http
                .get(self.url("/v1/merge-base"))
                .query(&[("a", a.to_string()), ("b", b.to_string())]),
        )
    }

    /// [`Client::merge_base`] with what merges count of squashes (`bases`,
    /// `squash`, `squashes_counted`; ADR 0129). An older server ignores the
    /// parameter and leaves them out. Costs the server more, so only the
    /// commands that use them ask.
    pub fn merge_base_counting(
        &self,
        a: &ChangesetId,
        b: &ChangesetId,
    ) -> Result<MergeBaseResponse> {
        self.json(self.http.get(self.url("/v1/merge-base")).query(&[
            ("a", a.to_string()),
            ("b", b.to_string()),
            ("squashes", "1".to_string()),
        ]))
    }

    /// [`Client::merge_base`], or with `counting` [`Client::merge_base_counting`],
    /// sent once within `timeout` like [`Client::diff_page_once`]: for a
    /// note that must not hold its command up.
    pub fn merge_base_once(
        &self,
        a: &ChangesetId,
        b: &ChangesetId,
        counting: bool,
        timeout: Duration,
    ) -> Result<MergeBaseResponse> {
        let mut query = vec![("a", a.to_string()), ("b", b.to_string())];
        if counting {
            query.push(("squashes", "1".to_string()));
        }
        let req = self.http.get(self.url("/v1/merge-base")).query(&query);
        self.json_once(req, timeout)
    }

    /// `GET /v1/refs`, sent once within `timeout`.
    pub fn refs_once(&self, timeout: Duration) -> Result<RefsResponse> {
        self.json_once(self.http.get(self.url("/v1/refs")), timeout)
    }

    /// The first `limit` entries of `id`'s log, full, sent once within
    /// `timeout`.
    pub fn log_once(&self, id: &ChangesetId, limit: u32, timeout: Duration) -> Result<LogResponse> {
        let req = self
            .http
            .get(self.url(&format!("/v1/log/{id}")))
            .query(&[("limit", limit.to_string())]);
        self.json_once(req, timeout)
    }

    /// `GET /v1/git/style` (ADR 0090).
    pub fn git_style(&self) -> Result<leep_core::api::GitStyleResponse> {
        self.json(self.http.get(self.url("/v1/git/style")))
    }

    /// `POST /v1/git/style`: record the store's commit style, or check it.
    pub fn set_git_style(&self, style: &str) -> Result<leep_core::api::GitStyleResponse> {
        let req = leep_core::api::GitStyleRequest {
            style: style.to_string(),
        };
        self.json(self.http.post(self.url("/v1/git/style")).json(&req))
    }

    pub fn merge(&self, req: &MergeRequest) -> Result<MergeResponse> {
        self.json(self.http.post(self.url("/v1/merge")).json(req))
    }

    pub fn rebase(&self, req: &RebaseRequest) -> Result<RebaseResponse> {
        self.json(self.http.post(self.url("/v1/rebase")).json(req))
    }

    /// `POST /v1/landed-copies` (ADR 0135): only on a server whose features
    /// name [`FEATURE_LANDED_COPIES`].
    pub fn landed_copies(&self, req: &LandedCopiesRequest) -> Result<LandedCopiesResponse> {
        self.json(self.http.post(self.url("/v1/landed-copies")).json(req))
    }

    /// [`Client::landed_copies`] sent once, within `timeout`.
    pub fn landed_copies_once(
        &self,
        req: &LandedCopiesRequest,
        timeout: Duration,
    ) -> Result<LandedCopiesResponse> {
        let req = self.http.post(self.url("/v1/landed-copies")).json(req);
        self.json_once(req, timeout)
    }

    /// [`Client::get_changeset`] asked once, within `timeout`.
    pub fn get_changeset_once(&self, id: &ChangesetId, timeout: Duration) -> Result<ChangesetInfo> {
        let req = self.http.get(self.url(&format!("/v1/changesets/{id}")));
        self.json_once(req, timeout)
    }

    pub fn land(&self, req: &LandRequest) -> Result<LandResponse> {
        self.land_reply(req).map(|r| r.answer)
    }

    /// [`land`](Self::land) with what the answer says beyond
    /// [`LandResponse`] (ADR 0135).
    pub fn land_reply(&self, req: &LandRequest) -> Result<LandReply> {
        let v: serde_json::Value = self.json(self.http.post(self.url("/v1/land")).json(req))?;
        crate::changes::changed();
        self.land_answer(v)
    }

    /// `POST /v1/land/check` (ADR 0060 section 3): what [`land_reply`]
    /// would answer now, with nothing landed, stored or moved. Only on a
    /// server whose features name [`FEATURE_LAND_CHECK`]. A full
    /// `land_check` class is asked again as a busy read is.
    ///
    /// [`land_reply`]: Self::land_reply
    pub fn land_check(&self, req: &LandCheckRequest) -> Result<LandReply> {
        let v: serde_json::Value = self.read_resending("checking", || {
            self.json(self.http.post(self.url("/v1/land/check")).json(req))
        })?;
        self.land_answer(v)
    }

    fn land_answer(&self, v: serde_json::Value) -> Result<LandReply> {
        let raw_skipped = v.get("skipped").filter(|s| !s.is_null()).cloned();
        let r: LandAnswer = serde_json::from_value(v).map_err(bad_answer)?;
        self.gather(r.notices);
        Ok(LandReply {
            answer: r.answer,
            moved: r.moved,
            skipped: r.skipped,
            raw_skipped,
            refused: r.refused,
            session_ended: r.session_ended,
        })
    }

    /// `read`, asked again while the server refuses it for being busy (503
    /// with `Leep-Refused`, ADR 0060), after `Retry-After` plus up to 50%
    /// jitter and a note on stderr naming `what` (with busy notes on): a
    /// person searching next to many agents waits a little instead of
    /// getting exit 3 after
    /// [`Client::send`]'s quick tries. At most [`READ_RESENDS`] times and
    /// [`READ_WAIT`] of waiting; a stated pause longer than
    /// [`MAX_RETRY_WAIT`] is reported, not waited out, and a client built
    /// without refusal retries (the MCP server) reports it at once. So is a
    /// refusal for the body budget, which [`Client::send`] has waited out.
    pub fn read_resending<T>(&self, what: &str, read: impl Fn() -> Result<T>) -> Result<T> {
        let mut refusals = 0;
        let mut waited = Duration::ZERO;
        loop {
            match read() {
                Err(e) if e.refused().is_some() && self.refusal_retries => {
                    let stated = Duration::from_millis(e.retry_after_ms().unwrap_or(1000));
                    let wait = jittered(stated);
                    if e.refused() == Some(REFUSED_BODY_BUDGET)
                        || stated > MAX_RETRY_WAIT
                        || refusals >= READ_RESENDS
                        || waited + wait > READ_WAIT
                    {
                        return Err(e);
                    }
                    if self.busy_notes {
                        eprintln!(
                            "{}; {what} again in {:.1}s",
                            e.message().trim_start_matches("server: "),
                            wait.as_secs_f64()
                        );
                    }
                    self.pause(wait);
                    waited += wait;
                    refusals += 1;
                }
                r => return r,
            }
        }
    }

    /// Sleep before a retry; in unit tests, record the pause instead when
    /// [`pauses`](Self::pauses) is set.
    fn pause(&self, wait: Duration) {
        #[cfg(test)]
        if let Some(p) = &self.pauses {
            let mut p = p.lock().unwrap();
            p.push(wait);
            assert!(p.len() < 10_000, "retries that never stop");
            return;
        }
        std::thread::sleep(wait);
    }

    /// [`land`](Self::land), sent again with the same land id after a
    /// timeout, a lost connection, a 5xx or a lost race. The id makes a
    /// repeat answer with the first one's result if that one landed, so a
    /// resend never lands twice. Without an id it is sent once, except
    /// after a refusal.
    ///
    /// A land the server refused to admit (503 `unavailable` with
    /// `Leep-Refused`, ADR 0060) is sent again, with or without an id,
    /// after `Retry-After` (at least [`ADMISSION_MIN_PAUSE`]) plus up to 50%
    /// jitter: the header says nothing was queued. For up
    /// to [`ADMISSION_WAIT`] of waiting, one stderr line per resend; a
    /// client built without refusal retries (the MCP server) reports it at
    /// once instead.
    ///
    /// An error after an attempt that may have reached the server, and that
    /// says nothing of it (a refusal to admit, a 429, a 401 or a 403, all
    /// given before the land id is looked up), is [`Delivery::Lost`]: the
    /// land may have been carried out. So is any answer from in front of the
    /// server, whatever its status (`from_in_front`).
    pub fn land_resending(&self, req: &LandRequest) -> Result<LandResponse> {
        self.land_resending_after(req, false)
    }

    /// [`land_resending`](Self::land_resending) for a land that, with
    /// `maybe_sent`, a request before this one (a [`Client::submit`] whose
    /// answer was lost) may have carried to the server already.
    pub fn land_resending_after(
        &self,
        req: &LandRequest,
        maybe_sent: bool,
    ) -> Result<LandResponse> {
        self.resend_lands(req, maybe_sent).map(|r| r.answer)
    }

    /// [`land_resending`](Self::land_resending) with the whole answer.
    pub fn land_reply_resending(&self, req: &LandRequest) -> Result<LandReply> {
        self.resend_lands(req, false)
    }

    /// `maybe_sent`: whether an attempt may have reached the server. The
    /// last error alone (a refused connection) would say nothing was sent.
    fn resend_lands(&self, req: &LandRequest, mut maybe_sent: bool) -> Result<LandReply> {
        let mut resends = 0;
        let mut waited = Duration::ZERO;
        loop {
            let r = self.land_reply(req).map_err(|e| match e.delivery() {
                Delivery::Foreign => from_in_front(e),
                _ => e,
            });
            // Whether this run's earlier attempts may have reached the server
            // decides what a last error that says nothing of it means.
            let sent_before = maybe_sent;
            if let Err(e) = &r {
                maybe_sent |= match e.delivery() {
                    Delivery::NotSent => false,
                    // Only a refusal for good keeps this one.
                    Delivery::Foreign => e.is_retryable(),
                    _ => e.refused().is_none(),
                };
            }
            let r = match r {
                Err(e)
                    if sent_before
                        && (matches!(e.delivery(), Delivery::NotSent | Delivery::Foreign)
                            || refused_unread(&e)) =>
                {
                    Err(e.with_delivery(Delivery::Lost))
                }
                r => r,
            };
            match r {
                Err(e) if e.refused().is_some() => {
                    let wait = jittered(
                        Duration::from_millis(e.retry_after_ms().unwrap_or(1000))
                            .max(ADMISSION_MIN_PAUSE),
                    );
                    if !self.refusal_retries || waited + wait > self.admission_wait {
                        return Err(if waited.is_zero() || sent_before {
                            e
                        } else {
                            let hint = format!(
                                "{:?} refused the land for {:.1}s while busy and nothing landed; \
                                 run `leep land` again later",
                                req.target_ref,
                                waited.as_secs_f64()
                            );
                            e.with_hint(hint)
                        });
                    }
                    if self.busy_notes {
                        eprintln!(
                            "{}",
                            land_refused_line(&req.target_ref, wait, waited, self.admission_wait)
                        );
                    }
                    self.pause(wait);
                    waited += wait;
                }
                Err(e) if req.land_id.is_some() && resends < LAND_RESENDS && resend_land(&e) => {
                    self.pause(Duration::from_millis(500 << resends));
                    resends += 1;
                }
                r => return r,
            }
        }
    }
}

/// A land's answer as `leep land` reads it: the [`LandResponse`], and
/// whether the land moved the ref and what it left out, as the server said
/// (both `None` from a server that does not say, ADR 0135).
#[derive(Clone, Debug)]
pub struct LandReply {
    pub answer: LandResponse,
    pub moved: Option<bool>,
    pub skipped: Option<Vec<LandSkip>>,
    /// `skipped` as it came, for `--json`: a reason this client does not
    /// know is passed on unchanged.
    pub raw_skipped: Option<serde_json::Value>,
    /// A land check's refusal beside its conflicts (`conflicts_first`).
    pub refused: Option<LandCheckRefused>,
    /// `Some(false)`: the land ended no session (a review ref, ADR 0095).
    pub session_ended: Option<bool>,
}

/// Largest total of a change's files sent with [`Client::submit`]. Past
/// this the round trips saved are a small part of the time, and files the
/// server has already would be sent for nothing.
const SUBMIT_FILES_MAX: u64 = 256 * 1024;

/// What became of one [`Client::submit`].
#[derive(Debug)]
pub enum Submitted {
    /// The files and the changeset are stored.
    Stored {
        id: ChangesetId,
        /// Not landed, because of a notice ([`SubmitLand::stop_on_notices`]).
        stopped: bool,
        /// The land's answer or its refusal, as the land's own request
        /// would have given it; `None` if none was asked for or it stopped.
        land: Option<Box<Result<LandReply>>>,
    },
    /// Do it with the separate requests.
    Separately {
        /// No answer said what came of the land: send the same land id.
        may_have_landed: bool,
    },
}

/// What a failed submit leaves to do.
enum AfterSubmit {
    /// Its changeset is stored and the error is the land's.
    Landing(SubmitStored),
    /// `reached`: the server may have worked on it.
    Separately { reached: bool },
    /// The server's own refusal of the change: the separate requests would
    /// get it too.
    Final,
}

fn after_submit(e: &CliError, sent: ChangesetId) -> AfterSubmit {
    let status = e.http_status();
    let failing = status.is_some_and(|s| s == 408 || s >= 500);
    match e.submitted() {
        // Another's answer: it says nothing of this one.
        Some(s) if s.changeset.is_some_and(|id| id != sent) => {
            return AfterSubmit::Separately { reached: true }
        }
        Some(s) if s.changeset.is_some() => return AfterSubmit::Landing(s.clone()),
        // The create failed: its own request asks again, or is refused too.
        Some(_) if failing => return AfterSubmit::Separately { reached: false },
        Some(_) => return AfterSubmit::Final,
        None => {}
    }
    match e.delivery() {
        Delivery::NotSent => AfterSubmit::Final,
        // An older server without the route. One that names the feature was
        // there before ([`Client::submits`]), so in a rolling update a proxy
        // may have asked that one first and sent the request on when it did
        // not answer.
        Delivery::Leep if matches!(status, Some(404 | 405)) => {
            AfterSubmit::Separately { reached: true }
        }
        // The body is refused, or nothing was admitted.
        Delivery::Leep if matches!(status, Some(411 | 413 | 415)) => {
            AfterSubmit::Separately { reached: false }
        }
        Delivery::Leep if e.refused().is_some() => AfterSubmit::Separately { reached: false },
        Delivery::Leep if !failing => AfterSubmit::Final,
        // No status of something in front of the server says that it kept
        // the request: nginx answers a request it passed on and got no
        // answer to with the 404 of its missing error page, the 405 of a
        // fallback that takes no POST, or the 413 of a location with a
        // smaller limit.
        _ => AfterSubmit::Separately { reached: true },
    }
}

/// What became of one [`Client::put_blob_batch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchPut {
    /// Every blob in it is stored; the server's count.
    Stored(u32),
    /// The server or something before it refused the path or the body's
    /// size, with this status: send the blobs one at a time.
    Refused(u16),
}

/// `e`, an answer to a land that no `Leep-` header shows to be the
/// server's. Something in front of it can answer after it passed the land
/// on: nginx answers a request it got no answer to with the 404 of its
/// missing error page, say. So the land is lost, and `e` says who answered
/// where its message does not, as a login page there reads like the
/// server's own refusal. An older server's refusal of the land is known by
/// its reason, and stays what it is.
fn from_in_front(e: CliError) -> CliError {
    const FRONT: &str = "something in front of the Leep server, not from Leep";
    let refused = [
        (error_code::NEEDS_REVIEW, NEEDS_REVIEW_MARKER),
        (error_code::NOT_SIGNED, NOT_SIGNED_MARKER),
        (error_code::PROMOTION_ONLY, PROMOTION_ONLY_MARKER),
        (error_code::REF_MISSING, MISSING_REF_MARKER),
    ];
    if e.from_leep()
        && refused
            .iter()
            .any(|(code, marker)| e.is_server(code, marker))
    {
        return e;
    }
    let who = if e.from_leep() {
        "an older Leep server or something in front of it"
    } else {
        FRONT
    };
    let e = e.with_delivery(Delivery::Lost);
    match e.http_status() {
        Some(status) if !e.message().contains(FRONT) => {
            e.map_message(|m| format!("{m} (HTTP {status} from {who})"))
        }
        _ => e,
    }
}

/// `e`, met before the request was sent.
fn unsent(e: CliError) -> CliError {
    e.with_delivery(Delivery::NotSent)
}

/// Whether `req` is sent again after its connection was lost, or its answer
/// was cut off: a read, a query sent as a POST, or an upload that is
/// content-addressed, so a repeat stores what the first one did. Not with
/// a query: a squash claim (ADR 0129) is sent once.
fn resendable(req: &reqwest::blocking::Request) -> bool {
    let (method, path) = (req.method(), req.url().path());
    let post = method == reqwest::Method::POST;
    method == reqwest::Method::GET
        || (post && path.ends_with("/v1/context"))
        || (method == reqwest::Method::PUT && path.starts_with("/v1/blobs/"))
        || (post && path.ends_with("/v1/blobs/upload"))
        || (post
            && req.url().query().is_none()
            && ["/v1/blobs/missing", "/v1/changesets"]
                .iter()
                .any(|p| path.ends_with(p)))
}

/// Whether a request was lost with its connection: the server was there, so
/// the next connection may well work. A refused connection or a timeout is
/// reported at once: neither passes in a second.
fn dropped(e: &reqwest::Error) -> bool {
    e.is_request() && !e.is_connect() && !e.is_timeout() && !e.is_redirect()
}

/// How long a request waits for its answer before stderr says so, and how
/// often it says so again.
const WAIT_NOTE_EVERY: Duration = Duration::from_secs(10);

/// How long the request at `url` asks the server to hold it before
/// answering: its `wait` parameter, in seconds; zero without one.
fn asked_hold(url: &reqwest::Url) -> Duration {
    url.query_pairs()
        .find(|(k, _)| k == "wait")
        .and_then(|(_, v)| v.parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .map(|s| Duration::from_secs_f64(s.min(86_400.0)))
        .unwrap_or_default()
}

/// The line [`Client::wait_note`] says.
fn wait_line(server: &str, waited: Duration, limit: Duration) -> String {
    format!(
        "still waiting for {server} to answer ({}s so far; this request gives up at {}s)",
        waited.as_secs(),
        limit.as_secs()
    )
}

/// After `hold`, calls `say` with the time waited every `every` until
/// dropped, at most once an interval among all notes sharing `said`; with
/// `once`, only the first time, and not at all once `said` has been used.
struct WaitNote {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WaitNote {
    fn start(
        hold: Duration,
        every: Duration,
        said: Arc<Mutex<Option<std::time::Instant>>>,
        once: bool,
        say: impl Fn(Duration) + Send + 'static,
    ) -> WaitNote {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        let thread = std::thread::spawn(move || {
            if !hold.is_zero()
                && !matches!(
                    stopped.recv_timeout(hold),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                )
            {
                return;
            }
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(every)
            {
                let now = std::time::Instant::now();
                let mut last = said.lock().unwrap();
                if once && last.is_some() {
                    return;
                }
                if last.is_some_and(|t| now.duration_since(t) < every / 2) {
                    continue;
                }
                *last = Some(now);
                drop(last);
                say(started.elapsed());
                if once {
                    return;
                }
            }
        });
        WaitNote {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for WaitNote {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The stderr line of a read the server refused and this client retries.
fn busy_read_line(reason: &str, wait: Duration) -> String {
    format!(
        "server busy ({reason}); trying again in {:.1}s",
        wait.as_secs_f64()
    )
}

/// The stderr line of a land the server refused to admit, sent again.
fn land_refused_line(target: &str, wait: Duration, waited: Duration, budget: Duration) -> String {
    format!(
        "{target:?} is busy, so the land was not admitted (nothing was done); \
         trying again in {:.1}s ({:.1}s of {}s waited)",
        wait.as_secs_f64(),
        waited.as_secs_f64(),
        budget.as_secs()
    )
}

/// Whether the server refused a land before looking up its id: such an
/// answer says nothing of an attempt before it.
pub fn refused_unread(e: &CliError) -> bool {
    e.refused().is_some() || matches!(e.http_status(), Some(401 | 403 | 429))
}

/// An error after which the land may or may not have happened, or may
/// succeed if sent again. `Conflict` here is only the 409 of a land that lost
/// the race too often; a land with conflicts is a 200 answer, never resent.
/// A refusal has a budget of its own.
fn resend_land(e: &CliError) -> bool {
    e.is_retryable()
        && e.refused().is_none()
        && matches!(
            e.kind(),
            ErrorKind::Timeout | ErrorKind::Server | ErrorKind::Unreachable | ErrorKind::Conflict
        )
}

/// A new random land id (ADR 0057): one per logical land, reused on every
/// retry of it.
/// A new random request id: 32 lowercase hex digits.
fn random_request_id() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the OS random source is available");
    hex::encode(b)
}

/// The request id of this process, made on first use: every request of one
/// CLI invocation carries it, so the server's log lines for the invocation
/// share it.
pub fn invocation_request_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(random_request_id)
}

pub fn new_land_id() -> LandId {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the OS random source is available");
    LandId::from_bytes(&b).expect("16 bytes is a valid land id")
}

/// One try of a request: the bytes of its body, and how long it took from
/// its start to the answer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sent {
    pub(crate) bytes: u64,
    pub(crate) took: Duration,
}

/// What one request has spent on refusals for the body budget.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RoomWait {
    /// The refused tries, the questions about them
    /// ([`Client::body_went_out`]) and the pauses.
    waited: Duration,
    paused: bool,
    /// Refused tries whose large body had gone out
    /// ([`Client::body_went_out`]).
    for_nothing: u32,
}

impl RoomWait {
    /// The pause after the refused try `sent`, whose answer stated `stated`;
    /// `None` when it would pass `most` in all, or [`MAX_SENT_AGAIN`]. After
    /// a body that went out for nothing the pause is at least twice what the
    /// try took, and doubles each time. The jitter spreads clients that were
    /// refused together.
    fn next(
        &mut self,
        stated: Option<Duration>,
        sent: Sent,
        went_out: bool,
        most: Duration,
    ) -> Option<Duration> {
        self.waited += sent.took;
        let mut least = stated
            .unwrap_or(Duration::from_secs(1))
            .max(ADMISSION_MIN_PAUSE);
        if went_out {
            self.for_nothing += 1;
            let again = u64::from(self.for_nothing);
            if again > 1 && sent.bytes.saturating_mul(again) > MAX_SENT_AGAIN {
                return None;
            }
            let longer = sent.took.saturating_mul(1 << self.for_nothing.min(16));
            least = least.max(longer.min(MAX_BODY_PAUSE));
        }
        let wait = jittered(least);
        if self.waited + wait > most {
            return None;
        }
        self.waited += wait;
        self.paused = true;
        Some(wait)
    }
}

/// `e`, the last answer to a request that waited for room in the body
/// budget. Only one that is a refusal too says that nothing was done; any
/// other speaks for itself.
pub(crate) fn waited_for_room(e: CliError, room: RoomWait) -> CliError {
    if !room.paused || e.refused() != Some(REFUSED_BODY_BUDGET) {
        return e;
    }
    let whole = match room.for_nothing {
        0 | 1 => String::new(),
        n => format!(
            ", though its data was sent {n} times: something in front of the server seems to \
             take a request whole before the server can refuse it"
        ),
    };
    e.with_hint(format!(
        "the server was too busy for this request for {:.1}s and did nothing with it{whole}; run \
         the command again later",
        room.waited.as_secs_f64()
    ))
}

/// Whether an answer is leep-server's 503 that says when to come back but not
/// that nothing was done: no `Leep-Refused`, no indexing wait (ADR 0058, a
/// wait of its own). Its database it could not reach, for one (`unavailable`,
/// `Retry-After: 2`). Read from the headers, so the body stays for the error.
fn away(resp: &Response) -> bool {
    let h = resp.headers();
    resp.status() == StatusCode::SERVICE_UNAVAILABLE
        && names_leep(h)
        && h.contains_key(RETRY_AFTER)
        && !h.contains_key(REFUSED_HEADER)
        && !h.contains_key(INDEXING_HEADER)
}

/// Whether the server refused the request for its body budget (`503`) or for
/// the token's share of it (`429`), both with `Leep-Refused: body-budget`,
/// which it does before the handler of any route.
fn no_room(resp: &Response) -> bool {
    matches!(resp.status().as_u16(), 429 | 503)
        && resp
            .headers()
            .get(REFUSED_HEADER)
            .is_some_and(|v| v == REFUSED_BODY_BUDGET)
}

/// The pause the server asked for. A missing or unparsable header counts as
/// one second, so a bare 429 is still retried gently. No number is so large
/// that adding to the pause overflows.
fn retry_after(resp: &Response) -> Option<Duration> {
    let secs = match resp.headers().get(RETRY_AFTER) {
        Some(v) => v.to_str().ok()?.trim().parse::<u64>().ok()?,
        None => 1,
    };
    Some(Duration::from_secs(secs.min(u32::MAX.into())))
}

/// `wait` plus up to half of it again, at random, so clients refused at the
/// same moment do not all come back at the same moment.
pub(crate) fn jittered(wait: Duration) -> Duration {
    let mut b = [0u8; 4];
    let r = match getrandom::fill(&mut b) {
        Ok(()) => f64::from(u32::from_le_bytes(b)) / f64::from(u32::MAX),
        Err(_) => 0.5,
    };
    wait.saturating_add((wait / 2).mul_f64(r))
}

/// The way on after the connection to the server was lost before its
/// answer came, or its answer was cut off: the address is right, and a write
/// (not a `read`) may or may not have taken effect.
fn lost_answer_hint(read: bool) -> String {
    if read {
        "the server was reached, so its address is right; the request that failed was a \
         read, so the command can be run again"
            .to_string()
    } else {
        "the server was reached, so its address is right, but the request may or may not \
         have taken effect before its answer was lost: see what the command was changing \
         (`leep status`, `leep log`, `leep refs`) before running it again"
            .to_string()
    }
}

/// What a timeout means and which limit passed: the connection's, after
/// which nothing was sent, or the request's, after which a write (not a
/// `read`, which changes nothing) may or may not have taken effect. Either
/// way the command can be run again.
fn timeout_hint(connect: bool, limit: Duration, read: bool) -> String {
    let whoami = "`leep whoami` shows which server is asked and where its URL comes from";
    if connect {
        format!(
            "the server did not take the connection within {} (the connect limit), so \
             nothing was sent; run the command again. {whoami}",
            seconds(CONNECT_TIMEOUT)
        )
    } else if read {
        format!(
            "the server did not answer within {} (this request's limit); run the command \
             again. {whoami}",
            seconds(limit)
        )
    } else {
        format!(
            "the server did not answer within {} (this request's limit); the request may \
             or may not have taken effect, so run the command again. {whoami}",
            seconds(limit)
        )
    }
}

/// The time `req` may take: its own, else [`SMALL_READ_TIMEOUT`] for a
/// [`small_read`] (set on it), else the client's [`REQUEST_TIMEOUT`].
fn limit_of(req: &mut reqwest::blocking::Request) -> Duration {
    if req.timeout().is_none() && small_read(req) {
        *req.timeout_mut() = Some(SMALL_READ_TIMEOUT);
    }
    req.timeout().copied().unwrap_or(REQUEST_TIMEOUT)
}

/// A limit as the hints say it: whole seconds, or tenths below that.
pub(crate) fn seconds(d: Duration) -> String {
    if d.subsec_millis() == 0 {
        format!("{}s", d.as_secs())
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

/// A GET whose answer is small and quick to make: refs, a page of at most
/// [`SMALL_LOG_PAGE`] log entries, reviews, notes, sessions and the like.
/// It gets [`SMALL_READ_TIMEOUT`]. Files, trees, diffs, blame, search,
/// blobs, filtered or unbounded history and anything that asks the server
/// to `wait` keep [`REQUEST_TIMEOUT`], and so do `merge-base` and
/// `review-status`: their answers are small, but their work grows with the
/// history (a merge base walks without a floor, a review status starts
/// with cold caches), so on a large repository a minute could fail them on
/// every try. Ref names keep their `/` in the path, so a ref route is told
/// by its first segment and its slow endings.
fn small_read(req: &reqwest::blocking::Request) -> bool {
    if req.method() != reqwest::Method::GET {
        return false;
    }
    let url = req.url();
    let asked = |name: &str| url.query_pairs().any(|(k, _)| k == name);
    if asked("wait") {
        return false;
    }
    let Some((_, rest)) = url.path().split_once("/v1/") else {
        return false;
    };
    let segs: Vec<&str> = rest.split('/').collect();
    match segs.as_slice() {
        ["health" | "ready" | "whoami" | "agents" | "notices" | "notes" | "sessions"]
        | ["review-requests"]
        | ["notes" | "sessions" | "review-requests", _]
        | ["git", "style"]
        | ["changesets", _, "signatures" | "reviews" | "checks"] => true,
        // A ref, its checks, a ref log page, a revision: names may hold `/`.
        ["refs" | "reflog", ..] => !matches!(segs.last(), Some(&"culprits" | &"overlaps")),
        ["resolve" | "resolve-prefix", _, ..] => true,
        // A page of history, if bounded and not filtered (the server
        // would search for a filter).
        ["log", _] => {
            let small_page = url
                .query_pairs()
                .find(|(k, _)| k == "limit")
                .and_then(|(_, v)| v.parse::<u32>().ok())
                .is_some_and(|n| n <= SMALL_LOG_PAGE);
            small_page && !(asked("path") || asked("author") || asked("extra"))
        }
        _ => false,
    }
}

/// Most bytes of one JSON answer the client reads, counted unpacked: a
/// named route's answer may come compressed (ADR 0149), and a small packed
/// answer must not fill memory. Far above any answer a server sends.
pub const MAX_JSON_ANSWER: u64 = 1 << 30;

/// A JSON answer read into memory up to [`MAX_JSON_ANSWER`] unpacked bytes,
/// refused past it, then decoded: parsing a whole buffer is faster than
/// parsing as it is read.
fn read_json<T: DeserializeOwned>(resp: Response) -> Result<T> {
    read_json_within(resp, MAX_JSON_ANSWER)
}

/// [`read_json`] with the limit `max`.
fn read_json_within<T: DeserializeOwned>(resp: Response, max: u64) -> Result<T> {
    decode_json(&read_bytes(resp, max).map_err(|(e, _)| bad_answer(e))?, max)
}

/// An answer's bytes, unpacked, up to one past `max`. An error means the
/// answer broke off, or did not unpack, before its end, after the bytes
/// it counts.
fn read_bytes(resp: Response, max: u64) -> std::result::Result<Vec<u8>, (std::io::Error, usize)> {
    use std::io::Read;
    let mut bytes = Vec::new();
    match resp.take(max + 1).read_to_end(&mut bytes) {
        Ok(_) => Ok(bytes),
        Err(e) => Err((e, bytes.len())),
    }
}

/// `bytes` decoded as JSON, refused past `max`.
fn decode_json<T: DeserializeOwned>(bytes: &[u8], max: u64) -> Result<T> {
    if bytes.len() as u64 > max {
        return Err(bad_answer(format_args!(
            "the answer is larger than {max} bytes unpacked"
        )));
    }
    serde_json::from_slice(bytes).map_err(bad_answer)
}

/// Whether reading an answer failed because it ended early (its
/// connection closed, or a packed body stopped), which a new request may
/// well not meet. A read that ran out of time is reported at once, as
/// [`dropped`] reports a timeout.
fn cut_short(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::TimedOut {
        return false;
    }
    let timed_out = e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
        .is_some_and(reqwest::Error::is_timeout);
    !timed_out
}

/// Most bytes of an answer's text the client reads, counted unpacked: an
/// error or a ready document is short, and a proxy's page is known by its
/// start, so a small packed answer cannot fill memory (ADR 0149).
pub const MAX_TEXT_ANSWER: u64 = 1 << 20;

/// An answer's text, as much of it as [`MAX_TEXT_ANSWER`] allows, and what
/// came before a read that failed.
fn read_text(resp: Response) -> String {
    read_text_within(resp, MAX_TEXT_ANSWER)
}

/// [`read_text`] with the limit `max`.
fn read_text_within(resp: Response, max: u64) -> String {
    use std::io::Read;
    let mut bytes = Vec::new();
    let _ = resp.take(max).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// An answer that does not decode as what was asked for.
fn bad_answer(e: impl std::fmt::Display) -> CliError {
    CliError::server(format!(
        "bad response from server: {}",
        leep_core::redact::text(&e.to_string())
    ))
    .retryable(false)
    .with_delivery(Delivery::Unreadable)
}

/// Whether an HTTPS proxy declined to open the tunnel (its CONNECT answered
/// something other than 2xx), and how. That is a policy answer, usually a
/// sandbox allow-list, not an outage: retrying cannot help. reqwest keeps
/// the proxy's status only as hyper-util's `TunnelError` text, so the error
/// chain is matched by message. `Some(true)` is a 407.
fn proxy_refusal(e: &(dyn std::error::Error + 'static)) -> Option<bool> {
    let mut cur = Some(e);
    while let Some(err) = cur {
        let text = err.to_string();
        if text.contains("tunnel error: proxy authorization required") {
            return Some(true);
        }
        if text.contains("tunnel error: unsuccessful") {
            return Some(false);
        }
        cur = err.source();
    }
    None
}

/// `server` as a hint's command shows it: without userinfo, which a pasted
/// command would carry into shell history, plus a note to add after the
/// hint when the address had a credential that must be given again.
pub(crate) fn hint_server(server: &str) -> (String, &'static str) {
    let bare = leep_core::redact::without_credentials(server);
    // Only the authority decides whether a command can be pasted at all; a
    // masked query value leaves a usable address short of that value.
    let start = bare.find("://").map_or(0, |i| i + 3);
    let end = bare[start..]
        .find(['/', '?', '#'])
        .map_or(bare.len(), |j| start + j);
    let lost_userinfo = bare != leep_core::redact::url(server);
    let note = if bare[start..end].contains("***") {
        " (the server's address is hidden here: give it in full)"
    } else {
        match (lost_userinfo, bare[end..].contains("***")) {
            (false, false) => "",
            (true, false) => {
                " (shown without the credential in the server's address: give it again)"
            }
            (false, true) => " (shown with its query values hidden: give them again)",
            (true, true) => {
                " (shown without the credential and with its query values hidden: give \
                 them again)"
            }
        }
    };
    (bare, note)
}

/// The next command to run, for a failed request whose error names none:
/// how to get a token the server takes, what the token may do, and when
/// running the command again is the answer. `echoed`: the answer carried
/// the request id, so the server's log has it.
fn next_step(e: CliError, server: &str, echoed: bool) -> CliError {
    if e.hint().is_some() {
        return e;
    }
    let (server, again) = hint_server(server);
    let hint = match e.kind() {
        ErrorKind::Auth
            if e.message().contains("token lacks")
                || e.message().contains("may not")
                || e.message().contains("not allowed")
                || e.message().contains("write access")
                || e.message().contains("reviewer") =>
        {
            "`leep whoami` shows this token's role, grants and where it comes from; use a \
             token that may do this (`leep auth login`, or ask the server's operator)"
                .to_string()
        }
        ErrorKind::Auth if e.message().contains("no token") => format!(
            "log in once with `leep auth login --server {server}`{again} (or set \
             LEEP_TOKEN); `leep whoami` shows where commands look for a token"
        ),
        ErrorKind::Auth => format!(
            "`leep whoami` shows which token was sent and where it comes from; log in \
             again with `leep auth login --server {server}`{again}"
        ),
        // Not a fault of the server (a database it cannot reach for now,
        // a land it could not admit after a forward got no answer), and
        // without `Leep-Refused` the request may have taken effect.
        ErrorKind::Server
            if echoed
                && e.http_status() == Some(503)
                && e.refused().is_none()
                && e.server_code() == Some(leep_core::api::error_code::UNAVAILABLE) =>
        {
            "this usually passes in a few seconds: run the command again then; if it was \
             changing something, see first whether the change was made"
                .to_string()
        }
        ErrorKind::Server if echoed => "the server failed; run the command again, and if it \
                                        keeps failing, report it with the request id below"
            .to_string(),
        ErrorKind::Server => "the answer did not come from leep-server, which may be stopped \
                              or restarting; run the command again later"
            .to_string(),
        ErrorKind::RateLimited => "the server is rate limiting this token; wait a minute and \
                                   run the command again"
            .to_string(),
        ErrorKind::Conflict if e.is_retryable() => "someone else moved the ref at the same \
                                                    time; run the command again"
            .to_string(),
        _ => return e,
    };
    e.with_hint(hint)
}

/// The error a non-success answer means, naming the request: by the id
/// the server echoed, else the one `sent`; and whether the answer carried
/// that id.
fn error_from(resp: Response, has_token: bool, sent: &str) -> (CliError, bool) {
    let echoed = resp
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let was_echoed = echoed.is_some();
    let id = Some(echoed.unwrap_or_else(|| sent.to_string()));
    let status = resp.status().as_u16();
    // Whether the request reached leep-server, which a land's id depends
    // on, takes a Leep- header: some gateways echo the request id too.
    // An older server without the header counts as something in front,
    // which keeps a land's id: the safe side.
    let proven = names_leep(resp.headers());
    let (e, leep) = classify(resp, has_token);
    let e = e
        .with_request_id(id)
        .with_http_status(status)
        .with_delivery(if proven {
            Delivery::Leep
        } else {
            Delivery::Foreign
        });
    let own = was_echoed && leep;
    (e.with_leep_answer(own), own)
}

/// Whether an answer carries a header only leep-server sends: `Leep-Version`
/// (servers since ADR 0120), or another `Leep-` header such as
/// `Leep-Refused` (ADR 0060).
fn names_leep(headers: &HeaderMap) -> bool {
    headers.keys().any(|k| k.as_str().starts_with("leep-"))
}

/// Whether an answer came from leep-server itself. A `Leep-` header settles
/// it ([`names_leep`]). An older server is known only by echoing the
/// request id (since error codes, ADR 0034), which some proxies do too, so
/// an echo counts only for a body that is not a page: Leep never answers
/// with HTML.
fn from_leep(version: bool, echoed: bool, html: bool) -> bool {
    version || (echoed && !html)
}

fn content_type(headers: &HeaderMap) -> Option<String> {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// A page: an HTML content type, or a body that starts like markup.
fn is_html(body: &str, content_type: Option<&str>) -> bool {
    content_type.is_some_and(|c| c.to_ascii_lowercase().contains("html"))
        || body.trim_start().starts_with('<')
}

/// The features in Leep's ready document, `None` for anything else: its
/// `status` is `ready` or `not ready`, and `failed` and `features` are
/// arrays, each left out when empty. Other keys only in an answer with
/// leep-server's headers (`from_leep`), as a newer server may add some; an
/// older server, whose answers have none, never sends any.
fn ready_features(body: &str, leep: bool) -> Option<Vec<String>> {
    let serde_json::Value::Object(map) = serde_json::from_str(body).ok()? else {
        return None;
    };
    let status = matches!(map.get("status")?.as_str()?, "ready" | "not ready");
    let arrays = ["failed", "features"]
        .iter()
        .all(|k| map.get(*k).is_none_or(|v| v.is_array()));
    let known = map
        .keys()
        .all(|k| matches!(k.as_str(), "status" | "failed" | "features"));
    if !status || !arrays || !(leep || known) {
        return None;
    }
    Some(
        map.get("features")
            .and_then(|f| f.as_array())
            .map(|f| {
                f.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// `502 Bad Gateway`, or only the code where it has no standard name (a
/// gateway's 530).
fn status_text(status: StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("{} {reason}", status.as_u16()),
        None => status.as_u16().to_string(),
    }
}

/// At most this many characters of a body that is not Leep's error.
pub const FOREIGN_TEXT_CHARS: usize = 160;

/// A body that is not Leep's error document, as one short line, if it is
/// plain text. A page (HTML) is not shown at all: it is someone else's
/// markup, often kilobytes of it.
fn foreign_text(body: &str, html: bool) -> Option<String> {
    let body = body.trim();
    if body.is_empty() || html {
        return None;
    }
    Some(short_line(body))
}

/// `text` as one line made safe with [`crate::fmt::one_line`], cut at
/// [`FOREIGN_TEXT_CHARS`].
fn short_line(text: &str) -> String {
    let line = crate::fmt::one_line(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    match line.char_indices().nth(FOREIGN_TEXT_CHARS) {
        Some((end, _)) => format!("{}...", &line[..end]),
        None => line,
    }
}

/// The message of an answer whose body is not Leep's error document. Only
/// an answer without Leep's headers is said to come from in front of it.
fn foreign_message(status: StatusCode, leep: bool, text: Option<String>) -> String {
    let st = status_text(status);
    match (leep, text) {
        (true, Some(t)) => format!("server: {t} ({st})"),
        (true, None) => format!("server returned {st}"),
        (false, text) => {
            let what =
                format!("HTTP {st} from something in front of the Leep server, not from Leep");
            match text {
                Some(t) => format!("{what}: {t}"),
                None => what,
            }
        }
    }
}

/// 401 and 403. The server explains a 401 only for a known token that has
/// expired: by `code` `token_expired`, or by message text on servers older
/// than error codes.
fn classify_auth(status: StatusCode, body: &str, has_token: bool) -> CliError {
    let parsed = serde_json::from_str::<ErrorResponse>(body).ok();
    let code = parsed.as_ref().and_then(|e| e.code.clone());
    let said = parsed
        .map(|e| crate::fmt::server_text(&e.error))
        .filter(|e| !e.is_empty());
    if status == StatusCode::FORBIDDEN {
        // The server's reason (no write access, or not a reviewer).
        return CliError::new(
            ErrorKind::Auth,
            said.unwrap_or_else(|| "token lacks write access".into()),
        )
        .with_server_code(code);
    }
    if !has_token {
        return CliError::new(
            ErrorKind::Auth,
            "authentication required: no token was sent, and the server needs one",
        )
        .with_server_code(code);
    }
    let expired = match code.as_deref() {
        Some(c) => c == error_code::TOKEN_EXPIRED,
        None => said.as_deref().is_some_and(|e| e.contains("token expired")),
    };
    // A spawned identity (ADR 0112) cannot log itself in: `leep auth login`
    // would sign in as a person. The server says so and names the spawner.
    let spawned = said
        .as_deref()
        .is_some_and(|e| e.contains("spawned identity"));
    let e = if spawned && (expired || code.as_deref() == Some(error_code::TOKEN_REVOKED)) {
        CliError::new(ErrorKind::Auth, said.unwrap_or_default()).with_hint(
            "the identity that spawned this one makes its tokens: ask it for a new one \
             (`leep agent spawn`) and set LEEP_TOKEN to it; `leep auth login` would log in \
             as someone else; `leep whoami` shows where the old token comes from",
        )
    } else if expired {
        CliError::new(
            ErrorKind::Auth,
            said.unwrap_or_else(|| "authentication required: token expired".into()),
        )
        .with_hint(
            "log in again with `leep auth login` (or get a new token from the server's \
             operator and set LEEP_TOKEN); `leep whoami` shows where the old one comes from",
        )
    } else if code.as_deref() == Some(error_code::TOKEN_REVOKED) {
        // The server says why, and whom to ask for another.
        CliError::new(
            ErrorKind::Auth,
            said.unwrap_or_else(|| "authentication required: this token was revoked".into()),
        )
        .with_hint("`leep whoami` shows where the token comes from")
    } else {
        CliError::new(
            ErrorKind::Auth,
            "authentication required: the server rejected the token (unknown or revoked)",
        )
    };
    e.with_server_code(code)
}

/// A 404 without leep-server's JSON error body came from something in front
/// of it (or from no Leep server at all), so it says nothing about the
/// revision or path asked for. Proxies that hide a server from anonymous
/// clients answer exactly this way, so without a token it is an auth error;
/// calling it "not found" sent agents hunting for a ref that exists.
fn foreign_not_found(has_token: bool) -> CliError {
    if !has_token {
        return CliError::new(
            ErrorKind::Auth,
            "authentication required: no token was sent and the server answered 404 \
             without a Leep error",
        )
        .with_hint(
            "a proxy in front of a server that needs a token hides it from requests \
             without one: log in with `leep auth login --server URL` (or set LEEP_TOKEN); \
             if a token is set, check the server URL with `leep whoami`",
        );
    }
    CliError::not_found("server returned 404 Not Found without a Leep error").with_hint(
        "check the server URL, including any path prefix (it comes from --server, \
         LEEP_SERVER or .leep/config.json); a server too old for this command answers so too",
    )
}

/// The error an answer means, and whether it came from leep-server itself.
fn classify(resp: Response, has_token: bool) -> (CliError, bool) {
    let status = resp.status();
    let version = names_leep(resp.headers());
    let echoed = resp.headers().contains_key(REQUEST_ID_HEADER);
    let ct = content_type(resp.headers());
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        // A login that ran out at a gateway reads the same as the server's
        // own refusal, but only the server's says the request reached it.
        let body = read_text(resp);
        let leep = from_leep(version, echoed, is_html(&body, ct.as_deref()));
        let e = classify_auth(status, &body, has_token);
        return (e.with_submitted(submitted_in(leep, &body)), leep);
    }
    // Only these promise that nothing was done: a 503 by the header, a 429
    // by this one value of it.
    let refused = resp
        .headers()
        .get(REFUSED_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| match status.as_u16() {
            503 => true,
            429 => *v == REFUSED_BODY_BUDGET,
            _ => false,
        })
        .map(str::to_string);
    let refused_wait = refused
        .as_ref()
        .and_then(|_| retry_after(&resp))
        .map(|w| w.as_millis() as u64);
    // A pause the server stated on a 429, kept so a caller that tries
    // again waits at least that long.
    let stated_wait = (status == StatusCode::TOO_MANY_REQUESTS
        && resp.headers().contains_key(RETRY_AFTER))
    .then(|| retry_after(&resp))
    .flatten()
    .map(|w| w.as_millis() as u64);
    let body = read_text(resp);
    let html = is_html(&body, ct.as_deref());
    let leep = from_leep(version, echoed, html);
    if status == StatusCode::BAD_REQUEST {
        if let Ok(amb) = serde_json::from_str::<AmbiguousPrefixResponse>(&body) {
            let mut candidates: Vec<String> =
                amb.candidates.iter().map(ToString::to_string).collect();
            if amb.truncated {
                candidates.push("...".into());
            }
            return (
                CliError::new(
                    ErrorKind::Ambiguous,
                    format!("server: {}", crate::fmt::server_text(&amb.error)),
                )
                .with_server_code(amb.code)
                .with_candidates(candidates)
                .with_hint("give more digits of the id; the candidates are listed above"),
                true,
            );
        }
    }
    let mut parsed = serde_json::from_str::<ErrorResponse>(&body).ok();
    if status == StatusCode::NOT_FOUND && parsed.is_none() {
        return (foreign_not_found(has_token), leep);
    }
    // A JSON error without Leep's headers came from in front of the server:
    // its words are not Leep's, so they get what plain text gets.
    if !leep {
        if let Some(e) = parsed.take() {
            let said = Some(short_line(&e.error)).filter(|t| !t.is_empty());
            return (foreign_error(status, said, stated_wait), false);
        }
    }
    let code = parsed.as_ref().and_then(|e| e.code.clone());
    let land = parsed.as_mut().and_then(|e| e.land.take());
    // Only the server's explicit `false` makes a 409 final; an older
    // server leaves `retry` out, and its 409 stays a lost race.
    let retry = parsed.as_ref().and_then(|e| e.retry);
    if let Some(info) = parsed.as_ref().and_then(|e| e.indexing.clone()) {
        if status == StatusCode::SERVICE_UNAVAILABLE {
            return (CliError::new(
                ErrorKind::Indexing,
                format!(
                    "indexing: {} changesets behind ({})",
                    info.behind,
                    crate::fmt::one_line(&info.kind)
                ),
            )
            .with_retry_after_ms(info.retry_after_ms)
            .with_server_code(code)
            .with_hint("the server's index is catching up; run the command again later, or pass --stale-ok"), true);
        }
    }
    // Made safe once here, for every command that shows it. A body that is
    // not Leep's is one short line at most, never a page.
    let msg = match parsed {
        Some(e) => {
            let said = crate::fmt::server_text(&e.error);
            if said.is_empty() {
                format!("server returned {}", status_text(status))
            } else {
                format!("server: {said} ({})", status_text(status))
            }
        }
        None if !leep => {
            return (
                foreign_error(status, foreign_text(&body, html), stated_wait),
                false,
            )
        }
        None => foreign_message(status, true, foreign_text(&body, html)),
    };
    let e = match status {
        // The server's request timeout cancels a request at any point,
        // possibly after it took effect: like a lost connection, the outcome
        // is unknown and running the command again is the answer.
        StatusCode::REQUEST_TIMEOUT => CliError::new(
            ErrorKind::Timeout,
            format!(
                "{msg}; the request may or may not have taken effect, so run the command again"
            ),
        ),
        StatusCode::TOO_MANY_REQUESTS => {
            let e = CliError::new(ErrorKind::RateLimited, msg);
            match stated_wait {
                Some(ms) => e.with_retry_after_ms(ms),
                None => e,
            }
        }
        // A server cap, not a passing condition: the same request fails again.
        StatusCode::PAYLOAD_TOO_LARGE => CliError::user(msg).with_hint(
            "the server caps request bodies (--max-blob-bytes for a file's contents, \
             --max-json-body-bytes for other requests); keep files this large out of the \
             repository or ask the server's operator to raise the limit",
        ),
        StatusCode::NOT_FOUND => CliError::not_found(msg),
        // The state the request was made against has changed (a note no
        // longer open, a base that moved): the same request does not help
        // until something else changes, so it is not resent.
        StatusCode::CONFLICT if retry == Some(false) => CliError::conflict(msg),
        // Otherwise only concurrent updates answer 409 (a land that kept
        // losing, a ref that moved); content conflicts are a normal land
        // answer.
        StatusCode::CONFLICT => CliError::lost_race(msg),
        s if s.is_server_error() && refused.is_some() => {
            let e = CliError::server(msg).with_hint(
                "the server refused the request before doing anything because it is busy; \
                 run the command again in a few seconds",
            );
            match refused_wait {
                Some(ms) => e.with_retry_after_ms(ms),
                None => e,
            }
        }
        s if s.is_server_error() => CliError::server(msg),
        _ => CliError::user(msg),
    };
    let e = e
        .with_server_code(code)
        .with_land_refusal(land)
        .with_refused(refused)
        .with_submitted(submitted_in(leep, &body));
    (e, leep)
}

/// What Leep's own error `body` says a submit stored before it failed.
fn submitted_in(leep: bool, body: &str) -> Option<Box<SubmitStored>> {
    #[derive(serde::Deserialize)]
    struct Failed {
        submitted: Box<SubmitStored>,
    }
    if !leep {
        return None;
    }
    serde_json::from_str::<Failed>(body)
        .ok()
        .map(|f| f.submitted)
}

/// The error of an answer from in front of the server: the kind its status
/// means, a message naming where it came from, and no code, land record or
/// refusal, which only Leep's own answers carry.
fn foreign_error(status: StatusCode, text: Option<String>, stated_wait: Option<u64>) -> CliError {
    let msg = foreign_message(status, false, text);
    match status {
        StatusCode::REQUEST_TIMEOUT => CliError::new(
            ErrorKind::Timeout,
            format!(
                "{msg}; the request may or may not have taken effect, so run the command again"
            ),
        ),
        StatusCode::TOO_MANY_REQUESTS => {
            let e = CliError::new(ErrorKind::RateLimited, msg);
            match stated_wait {
                Some(ms) => e.with_retry_after_ms(ms),
                None => e,
            }
        }
        StatusCode::PAYLOAD_TOO_LARGE => CliError::user(msg).with_hint(
            "something in front of the server caps request bodies; keep files this large out \
             of the repository or ask the server's operator to raise the limit",
        ),
        StatusCode::NOT_FOUND => CliError::not_found(msg),
        StatusCode::CONFLICT => CliError::lost_race(msg),
        s if s.is_server_error() => CliError::server(msg),
        _ => CliError::user(msg),
    }
}

#[cfg(test)]
mod tests {

    /// A page answering the cursor it was asked with stops paging; empty
    /// pages that move the cursor on are followed to the end.
    #[test]
    fn paging_stops_on_a_cursor_that_does_not_move() {
        let calls = std::cell::Cell::new(0);
        let stuck = |_: &str, q: &LogQuery| -> Result<(LogPageParts<u32>, Option<ChangesetId>)> {
            calls.set(calls.get() + 1);
            assert!(calls.get() < 10, "asked for ever");
            let _ = q;
            Ok(((vec![], Some("c1".into()), None, None), None))
        };
        let err = pages("main", &LogQuery::default(), 50, stuck).unwrap_err();
        assert!(err.to_string().contains("(c1)"), "{err}");
        assert_eq!(calls.get(), 2);

        // Empty pages with new cursors (a filter stopped at a work limit).
        let moving = |_: &str, q: &LogQuery| -> Result<(LogPageParts<u32>, Option<ChangesetId>)> {
            Ok(match q.after.as_deref() {
                None => ((vec![], Some("c1".into()), None, None), None),
                Some("c1") => ((vec![], Some("c2".into()), None, None), None),
                _ => ((vec![7], None, None, None), None),
            })
        };
        let ((entries, next, _, _), _) = pages("main", &LogQuery::default(), 50, moving).unwrap();
        assert_eq!((entries, next), (vec![7], None));

        let n = std::cell::Cell::new(0);
        let err = all_pages(
            |_, after| {
                n.set(n.get() + 1);
                assert!(n.get() < 10, "asked for ever");
                Ok(after.map_or("a", |_| "b").to_string())
            },
            |p: &String| Some(p.clone()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("(b)"), "{err}");
        let got = all_pages(
            |_, after| {
                Ok(match after {
                    None => "a",
                    Some("a") => "b",
                    _ => "end",
                }
                .to_string())
            },
            |p: &String| (p != "end").then(|| p.clone()),
        )
        .unwrap();
        assert_eq!(got, ["a", "b", "end"]);
    }

    #[test]
    fn event_waits_keep_their_milliseconds() {
        assert_eq!(wait_param(Duration::from_millis(250)), "0.250");
        assert_eq!(wait_param(Duration::from_secs(30)), "30.000");
    }
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// `client` with the pauses before its retries recorded, not slept: a
    /// wait is checked by what it was set to, not by the clock, which a
    /// busy machine stretches.
    fn recording(mut client: Client) -> (Client, Arc<Mutex<Vec<Duration>>>) {
        let pauses = Arc::new(Mutex::new(Vec::new()));
        client.pauses = Some(pauses.clone());
        (client, pauses)
    }

    /// Whether each pause is `wait` plus up to half of it again.
    fn jittered_from(pauses: &[Duration], wait: Duration) -> bool {
        pauses
            .iter()
            .all(|p| (wait..=wait.mul_f64(1.5)).contains(p))
    }

    /// A login hint never pastes a credential, and says when one must be
    /// given again.
    #[test]
    fn a_hint_names_the_server_without_its_credential() {
        let (shown, again) = hint_server("https://bot:hunter2@leep.example/repo");
        assert_eq!(shown, "https://leep.example/repo");
        assert!(again.contains("give it again"), "{again}");
        let (shown, again) = hint_server("https://leep.example/repo");
        assert_eq!((shown.as_str(), again), ("https://leep.example/repo", ""));
        // A masked query value is not a hidden address.
        let (shown, again) = hint_server("https://leep.example/x?token=SECRET");
        assert_eq!(shown, "https://leep.example/x?token=***");
        assert!(again.contains("query values hidden"), "{again}");
        assert!(!again.contains("address is hidden"), "{again}");
        let (_, again) = hint_server("https://u:pw@leep.example/x?token=SECRET");
        assert!(
            again.contains("credential") && again.contains("query"),
            "{again}"
        );
        // A password that lost its `@` hides the authority itself.
        let (shown, again) = hint_server("https://bot:hunter2x/repo");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(again.contains("hidden"), "{again}");
        let e = next_step(
            CliError::new(ErrorKind::Auth, "no token was sent"),
            "https://bot:hunter2@leep.example",
            true,
        );
        let hint = e.hint().unwrap();
        assert!(!hint.contains("hunter2") && !hint.contains("***"), "{hint}");
        assert!(hint.contains("--server https://leep.example`"), "{hint}");
    }

    /// A server URL with a password in it never reaches a message: not
    /// the client's own text, not reqwest's, not the hint.
    #[test]
    fn an_unreachable_server_is_named_without_its_password() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);
        let c = Client::with_token(&format!("http://leep:SENTINEL@{addr}"), None);
        let e = c.whoami().unwrap_err();
        let all = format!("{e} {}", e.hint().unwrap_or(""));
        assert!(!all.contains("SENTINEL"), "{all}");
        assert!(all.contains(&format!("http://***@{addr}")), "{all}");
    }

    /// Asking for notices, which are advisory, gives up after a few
    /// seconds on a server that does not answer, instead of holding the
    /// command (or the MCP tool call) for the request timeout.
    #[test]
    fn notices_give_up_soon() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in listener.incoming() {
                held.push(conn);
            }
        });
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let c = Client::new(&url).with_session(Some("k"));
            let _ = tx.send(c.notices_now().is_err());
        });
        let failed = rx
            .recv_timeout(NOTICE_TIMEOUT * 3)
            .expect("notices_now waited past its timeout");
        assert!(failed);
    }

    /// After a refused connect the best-effort requests are not sent, so an
    /// offline `leep status` pays for one connect, not three (about 2 s
    /// each on Windows). Any answer ends that.
    #[test]
    fn best_effort_requests_skip_a_server_that_refused() {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let c = Client::new(&format!("http://u:hunter2@{addr}"));
        assert!(!c.refused_lately());
        assert!(c.get_ref("main").is_err());
        assert!(c.refused_lately());
        let (_, seen) = stub_on(
            TcpListener::bind(addr).unwrap(),
            &["HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n"],
        );
        let notes = c.notes_on(&["a.rs".to_string()], None, Duration::from_secs(2));
        let skipped = notes.unwrap_err().to_string();
        assert!(skipped.contains("refused a moment ago"), "{skipped}");
        assert!(!skipped.contains("hunter2"), "{skipped}");
        assert!(c.clone().notices_now().is_err());
        assert_eq!(seen.load(Ordering::SeqCst), 0);
        // A request the command needs is still sent, and its answer ends
        // the skip.
        assert!(c.get_ref("main").is_err());
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert!(!c.refused_lately());
        assert!(c.notices_now().is_err());
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    /// An answer that promises more bytes than it sends before the
    /// connection closes.
    const CUT: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                       content-length: 40\r\nconnection: close\r\n\r\n{\"name\":\"ma";
    const WHOLE: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: 29\r\nconnection: close\r\n\r\n\
                         {\"name\":\"main\",\"target\":null}";

    /// A read whose answer broke off once is asked again, and gets the
    /// whole answer.
    #[test]
    fn a_read_cut_once_is_read_again() {
        let (url, seen) = stub(&[CUT, WHOLE]);
        let c = Client::new(&url);
        let r: serde_json::Value = c.json(c.http.get(c.url("/v1/refs/main"))).unwrap();
        assert_eq!(r["name"], "main");
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        // The same through an index-backed read.
        let (url, seen) = stub(&[CUT, WHOLE]);
        let c = Client::new(&url);
        let r: serde_json::Value = c.indexed(|| c.http.get(c.url("/v1/search/x"))).unwrap();
        assert_eq!(r["name"], "main");
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    /// A read whose answer always breaks off is asked as often as one whose
    /// connection is lost, then fails saying the answer was bad.
    #[test]
    fn a_read_always_cut_gives_up_after_the_resends() {
        let (url, seen) = stub(&[CUT]);
        let c = Client::new(&url);
        let e = c
            .json::<serde_json::Value>(c.http.get(c.url("/v1/refs/main")))
            .unwrap_err();
        assert!(e.to_string().contains("was cut off after 11 bytes"), "{e}");
        assert!(e.hint().unwrap().contains("was a read"), "{e:?}");
        assert_eq!(e.delivery(), Delivery::Unreadable);
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1 + DROPPED_RESENDS as usize,
            "{e}"
        );
        // No new try after the caller's time limit. The first is sent
        // however late it starts, and the pause after it is longer than
        // the limit, so a slow machine sends the one try too.
        let (url, seen) = stub(&[CUT]);
        let c = Client::new(&url).until(std::time::Instant::now() + Duration::from_millis(50));
        c.json::<serde_json::Value>(c.http.get(c.url("/v1/refs/main")))
            .unwrap_err();
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    /// An answer that came whole but does not decode is not asked again,
    /// and neither is a request that is not a read.
    #[test]
    fn a_whole_bad_answer_and_a_cut_write_are_sent_once() {
        let bad = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                   content-length: 5\r\nconnection: close\r\n\r\nnot j";
        let (url, seen) = stub(&[bad, WHOLE]);
        let c = Client::new(&url);
        let e = c
            .json::<serde_json::Value>(c.http.get(c.url("/v1/refs/main")))
            .unwrap_err();
        assert!(e.to_string().contains("bad response from server"), "{e}");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        let (url, seen) = stub(&[CUT, WHOLE]);
        let c = Client::new(&url);
        let e = c
            .json::<serde_json::Value>(c.http.post(c.url("/v1/notes")).json(&serde_json::json!({})))
            .unwrap_err();
        assert!(e.to_string().contains("was cut off after 11 bytes"), "{e}");
        let hint = e.hint().unwrap();
        assert!(hint.contains("may or may not have taken effect"), "{hint}");
        assert!(e.unsure().is_some());
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    /// A cut answer to an upload that a lost connection sends again is
    /// sent again too; with a query (a squash claim) it is not.
    #[test]
    fn a_cut_answer_is_sent_again_where_a_lost_connection_is() {
        let (url, seen) = stub(&[CUT, WHOLE]);
        let c = Client::new(&url);
        let post = |path: &str| c.http.post(c.url(path)).json(&serde_json::json!({}));
        let r: serde_json::Value = c.json(post("/v1/changesets")).unwrap();
        assert_eq!(r["name"], "main");
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        let (url, seen) = stub(&[CUT, WHOLE]);
        let c = Client::new(&url);
        let claim = c
            .http
            .post(c.url("/v1/changesets?squash_of=x"))
            .json(&serde_json::json!({}));
        c.json::<serde_json::Value>(claim).unwrap_err();
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    /// A ref move whose answer broke off is not sent again, and says that
    /// it may have moved the ref.
    #[test]
    fn a_cut_answer_to_a_ref_move_says_it_may_have_moved() {
        let (url, seen) = stub(&[CUT, WHOLE]);
        let c = Client::new(&url);
        let req = CasRefRequest {
            expected: None,
            new: None,
            operation: None,
            message: None,
        };
        let e = c.cas_ref("topic", &req).unwrap_err();
        assert!(e.to_string().contains("was cut off after 11 bytes"), "{e}");
        let hint = e.hint().unwrap();
        assert!(hint.contains("may or may not have taken effect"), "{hint}");
        assert!(e.unsure().is_some());
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    /// A connection lost once the request went out is not a wrong address:
    /// a write may have taken effect, a read can be sent again.
    #[test]
    fn a_connection_lost_after_sending_says_what_it_may_have_done() {
        // The stub reads each request and closes without a byte.
        let (url, seen) = stub(&[""]);
        let c = Client::new(&url);
        let e = c
            .json::<serde_json::Value>(c.http.post(c.url("/v1/notes")).json(&serde_json::json!({})))
            .unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("was lost before its answer came"), "{msg}");
        assert!(!msg.contains("check the URL"), "{msg}");
        let hint = e.hint().unwrap();
        assert!(hint.contains("may or may not have taken effect"), "{hint}");
        assert!(e.unsure().is_some());
        assert_eq!(seen.load(Ordering::SeqCst), 1, "a note is not sent again");
        let (url, seen) = stub(&[""]);
        let c = Client::new(&url);
        let e = c
            .json::<serde_json::Value>(c.http.get(c.url("/v1/refs/main")))
            .unwrap_err();
        assert!(e.hint().unwrap().contains("was a read"), "{e:?}");
        assert_eq!(seen.load(Ordering::SeqCst), 1 + DROPPED_RESENDS as usize);
    }

    /// A loop of redirects at the same address has its own words, not
    /// those of a lost connection.
    #[test]
    fn a_redirect_loop_is_not_told_as_a_lost_connection() {
        let (url, _) = stub(&[
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: /v1/refs/main\r\n\
                               content-length: 0\r\nconnection: close\r\n\r\n",
        ]);
        let c = Client::new(&url);
        let e = c
            .json::<serde_json::Value>(c.http.get(c.url("/v1/refs/main")))
            .unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("redirects that did not end"), "{msg}");
        assert!(!msg.contains("was lost"), "{msg}");
    }

    /// A server that answered and then refuses connections is not at a
    /// wrong address; one that never answered keeps today's words.
    #[test]
    fn a_refusal_after_an_answer_says_the_address_is_right() {
        let (url, _) = serve_bytes(
            "200 OK",
            "content-type: application/json\r\n".into(),
            br#"{"name":"main","target":null}"#.to_vec(),
        );
        let c = Client::new(&url);
        let get = || c.json::<serde_json::Value>(c.http.get(c.url("/v1/refs/main")));
        get().unwrap();
        // The one-answer server is gone once its thread ends.
        let mut e = get().unwrap_err();
        for _ in 0..50 {
            if e.delivery() == Delivery::NotSent {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            e = get().unwrap_err();
        }
        let msg = e.to_string();
        assert!(msg.contains("stopped answering"), "{msg}");
        assert!(e.hint().unwrap().contains("not sent"), "{e:?}");
        assert!(!e.hint().unwrap().contains("check the URL"), "{e:?}");
        assert_eq!(e.unsure(), None);
        let fresh = Client::new(&url);
        let e = fresh
            .json::<serde_json::Value>(fresh.http.get(fresh.url("/v1/refs/main")))
            .unwrap_err();
        assert!(e.to_string().starts_with("cannot reach"), "{e}");
        assert!(e.hint().unwrap().contains("check the URL"), "{e:?}");
    }

    /// `needed_features` sends `/v1/ready` again after a lost connection;
    /// `server_features` sends it once.
    #[test]
    fn needed_features_are_asked_again_after_a_lost_connection() {
        let ready = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: 47\r\nconnection: close\r\n\r\n\
                     {\"status\":\"ready\",\"failed\":[],\"features\":[\"x\"]}";
        let (url, seen) = stub(&["", ready]);
        assert_eq!(Client::new(&url).needed_features().unwrap(), vec!["x"]);
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        let (url, seen) = stub(&["", ready]);
        Client::new(&url).server_features().unwrap_err();
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    /// Answers each connection with the next canned response (the last one
    /// repeats) and counts the requests it saw.
    fn stub(responses: &[&'static str]) -> (String, Arc<AtomicUsize>) {
        stub_on(TcpListener::bind("127.0.0.1:0").unwrap(), responses)
    }

    /// [`stub`] on `listener`.
    fn stub_on(listener: TcpListener, responses: &[&'static str]) -> (String, Arc<AtomicUsize>) {
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(AtomicUsize::new(0));
        let count = seen.clone();
        let responses = responses.to_vec();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = [0u8; 4096];
                let mut got = Vec::new();
                while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = conn.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                let i = count
                    .fetch_add(1, Ordering::SeqCst)
                    .min(responses.len() - 1);
                conn.write_all(echoing(responses[i], &got).as_bytes())
                    .unwrap();
            }
        });
        (url, seen)
    }

    /// [`stub`], also keeping each request's head.
    fn recording_stub(responses: Vec<String>) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let heads = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = [0u8; 4096];
                let mut got = Vec::new();
                while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = conn.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                let i = {
                    let mut h = heads.lock().unwrap();
                    h.push(String::from_utf8_lossy(&got).to_lowercase());
                    (h.len() - 1).min(responses.len() - 1)
                };
                conn.write_all(echoing(&responses[i], &got).as_bytes())
                    .unwrap();
            }
        });
        (url, seen)
    }

    /// Marks a stub's answer as not echoing the request id: from a server
    /// older than request ids, or from something in front of the server.
    const NO_ECHO: &str = "x-stub-no-echo: 1\r\n";

    /// `response` with the request's id echoed, as leep-server does (since
    /// request ids), so that the client takes it as the server's own. Not
    /// for an answer that names an id of its own or carries [`NO_ECHO`].
    fn echoing(response: &str, request: &[u8]) -> String {
        let head = String::from_utf8_lossy(request).to_lowercase();
        let id = head
            .lines()
            .find_map(|l| l.strip_prefix("x-request-id: "))
            .map(str::trim);
        let lower = response.to_lowercase();
        match (id, response.find("\r\n")) {
            (Some(id), Some(eol))
                if !lower.contains("\r\nx-request-id:") && !response.contains(NO_ECHO) =>
            {
                format!(
                    "{}\r\nx-request-id: {id}{}",
                    &response[..eol],
                    &response[eol..]
                )
            }
            _ => response.to_string(),
        }
    }

    fn reply(status: &str, extra: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{extra}content-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn a_reused_land_id_carries_the_record() {
        let (a, b, c) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        let id = "00112233445566778899aabbccddeeff";
        let body = format!(
            r#"{{"error":"invalid input: land id {id} already landed {a}; use a new land id to land {c}","code":"land_id_reused","land":{{"land_id":"{id}","changeset":"{a}","landed":"{b}"}}}}"#
        );
        let (url, _) = recording_stub(vec![reply("400 Bad Request", "", &body)]);
        let req = LandRequest {
            changeset: c.parse().unwrap(),
            target_ref: "main".into(),
            create: None,
            land_id: Some(id.parse().unwrap()),
        };
        let e = Client::new(&url).land(&req).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::User);
        assert_eq!(e.server_code(), Some("land_id_reused"));
        let land = e.land_refusal().expect("the record");
        assert_eq!(land.land_id.to_string(), id);
        assert_eq!(land.changeset.to_string(), a);
        assert_eq!(land.landed.map(|l| l.to_string()), Some(b.clone()));
        assert_eq!(e.to_json()["error"]["land"]["landed"], b);

        // An older server sends only the text.
        let old = format!(
            r#"{{"error":"invalid input: land id {id} already landed {a}; use a new land id to land {c}"}}"#
        );
        let (url, _) = recording_stub(vec![reply("400 Bad Request", "", &old)]);
        let e = Client::new(&url).land(&req).unwrap_err();
        assert!(e.land_refusal().is_none());
        assert!(e.to_json()["error"].get("land").is_none());
    }

    /// Policy refusals moved from 400 to 422 (ADR 0085). This client's
    /// mapping predates that: any other 4xx is a user error, so they still
    /// exit 1 and `land`'s hint, keyed on code and marker, still applies.
    #[test]
    fn a_policy_422_is_a_user_error_with_its_code() {
        let c = "c".repeat(64);
        let req = LandRequest {
            changeset: c.parse().unwrap(),
            target_ref: "main".into(),
            create: None,
            land_id: None,
        };
        for (status, text, code) in [
            ("422 Unprocessable Entity", "", r#","code":"needs_review""#),
            (
                "400 Bad Request",
                "invalid input: ",
                r#","code":"needs_review""#,
            ),
            ("422 Unprocessable Entity", "", ""),
        ] {
            let body = format!(
                r#"{{"error":"{text}changeset {c} {NEEDS_REVIEW_MARKER}: path a needs approval from any reviewer"{code}}}"#
            );
            let (url, _) = recording_stub(vec![reply(status, "", &body)]);
            let e = Client::new(&url).land(&req).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::User, "{status}");
            assert_eq!(e.exit_code(), 1);
            assert!(e.is_server(error_code::NEEDS_REVIEW, NEEDS_REVIEW_MARKER));
        }
    }

    fn indexing_503() -> String {
        reply(
            "503 Service Unavailable",
            "retry-after: 1\r\nleep-indexing: kind=history-tree-v4; behind=5210\r\n",
            r#"{"error":"indexing: history-tree-v4 is 5210 changesets behind; retry in 1s","indexing":{"kind":"history-tree-v4","behind":5210,"retry_after_ms":100}}"#,
        )
    }

    #[test]
    fn indexed_queries_send_the_header_and_retry_an_indexing_503() {
        let ok = reply("200 OK", "", r#"{"entries":[]}"#);
        let (url, heads) = recording_stub(vec![indexing_503(), ok]);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let log = Client::new(&url).log(&id, &LogQuery::default()).unwrap();
        assert!(log.entries.is_empty());
        let heads = heads.lock().unwrap().clone();
        assert_eq!(heads.len(), 2, "one retry");
        assert!(
            heads.iter().all(|h| h.contains("leep-indexing: retry")),
            "{heads:?}"
        );

        let (url, heads) = recording_stub(vec![reply("200 OK", "", r#"{"entries":[]}"#)]);
        Client::new(&url)
            .with_stale_ok(true)
            .log(&id, &LogQuery::default())
            .unwrap();
        assert!(heads.lock().unwrap()[0].contains("leep-indexing: stale-ok"));
    }

    /// A read sent again after a cut answer goes on with the wait for the
    /// index it began: its count of retries and its time limit are the
    /// read's, not each try's.
    #[test]
    fn a_cut_answer_does_not_start_the_index_wait_again() {
        let id = ChangesetId(Hash::of_blob(b"x"));
        let ok = reply("200 OK", "", r#"{"entries":[]}"#);
        let answers = || vec![indexing_503(), CUT.to_string(), indexing_503(), ok.clone()];
        // One retry for the whole read, through `indexed` and the log read.
        let (url, heads) = recording_stub(answers());
        let c = Client::new(&url).with_index_retries(Duration::from_secs(5), 1);
        let e = c.blame(&id, "f").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Indexing, "{e}");
        assert_eq!(heads.lock().unwrap().len(), 3);
        let (url, heads) = recording_stub(answers());
        let c = Client::new(&url).with_index_retries(Duration::from_secs(5), 1);
        let e = c.log(&id, &LogQuery::default()).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Indexing, "{e}");
        assert_eq!(heads.lock().unwrap().len(), 3);
        // A time limit the first wait and the pause after the cut (at
        // least 200 ms) use up. A slow machine may use it up sooner, with
        // fewer requests; a wait started afresh would make a 4th.
        let (url, heads) = recording_stub(answers());
        let c = Client::new(&url).with_index_retries(Duration::from_millis(250), u32::MAX);
        let e = c.log(&id, &LogQuery::default()).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Indexing, "{e}");
        assert!(heads.lock().unwrap().len() <= 3);
    }

    #[test]
    fn an_indexing_503_past_the_wait_is_an_indexing_error() {
        let (url, heads) = recording_stub(vec![indexing_503()]);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let e = Client::new(&url)
            .with_index_retries(Duration::from_secs(5), 1)
            .blame(&id, "f")
            .unwrap_err();
        assert_eq!(heads.lock().unwrap().len(), 2, "one retry within the wait");
        assert_eq!(e.kind(), ErrorKind::Indexing);
        assert!(e.is_retryable());
        assert_eq!(e.exit_code(), crate::error::exit::SERVER);
        assert_eq!(e.retry_after_ms(), Some(100));
        assert_eq!(e.to_json()["error"]["retry_after_ms"], 100);
        assert!(
            e.message().contains("5210 changesets behind"),
            "{}",
            e.message()
        );
    }

    const LIMITED_NOW: &str = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 0\r\n\
        content-type: application/json\r\ncontent-length: 52\r\nconnection: close\r\n\r\n\
        {\"error\":\"rate limit exceeded; retry after 1s     \"}";
    const LIMITED_LONG: &str = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 60\r\n\
        content-type: application/json\r\ncontent-length: 52\r\nconnection: close\r\n\r\n\
        {\"error\":\"rate limit exceeded; retry after 60s    \"}";
    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
        content-length: 17\r\nconnection: close\r\n\r\n{\"refs\":{}}      ";

    #[test]
    fn every_request_names_the_invocation_and_errors_carry_the_id() {
        // A server from before codes and request ids: no echo, no code.
        let old = reply("404 Not Found", NO_ECHO, r#"{"error":"not found: x"}"#);
        let (url, heads) = recording_stub(vec![old]);
        let c = Client::new(&url);
        assert_eq!(c.request_id(), invocation_request_id());
        let e = c.resolve("x").unwrap_err();
        let sent = c.request_id();
        assert!(
            heads.lock().unwrap()[0].contains(&format!("x-request-id: {sent}")),
            "{:?}",
            heads.lock().unwrap()
        );
        assert_eq!(e.request_id(), Some(sent.as_str()));
        assert_eq!(e.server_code(), None);
        assert_eq!(e.kind(), ErrorKind::NotFound);

        // A newer server echoes the id it used and names the error.
        let new = reply(
            "404 Not Found",
            "x-request-id: srv-1\r\n",
            r#"{"error":"not found: x","code":"not_found","request_id":"srv-1"}"#,
        );
        let (url, heads) = recording_stub(vec![new]);
        let c = Client::new(&url);
        c.new_request_id();
        assert_ne!(c.request_id(), invocation_request_id());
        let clone = c.clone();
        let e = clone.resolve("x").unwrap_err();
        assert!(heads.lock().unwrap()[0].contains(&format!("x-request-id: {}", c.request_id())));
        assert_eq!(e.request_id(), Some("srv-1"));
        assert_eq!(e.server_code(), Some("not_found"));
        assert_eq!(e.to_json()["error"]["request_id"], "srv-1");
    }

    #[test]
    fn a_limited_get_is_retried_after_the_pause_the_server_asks_for() {
        let (url, seen) = stub(&[LIMITED_NOW, LIMITED_NOW, OK]);
        let client = Client::new(&url).with_busy_notes(true);
        let refs = client.refs().unwrap();
        assert!(refs.refs.is_empty());
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        // Said once on stderr, like a refused read.
        assert!(client.busy_noted.load(Ordering::SeqCst));
    }

    #[test]
    fn a_get_gives_up_after_a_bounded_number_of_tries() {
        let (url, seen) = stub(&[LIMITED_NOW]);
        let e = Client::new(&url).refs().unwrap_err();
        assert!(e.to_string().contains("rate limit exceeded"), "{e}");
        assert_eq!(seen.load(Ordering::SeqCst), MAX_ATTEMPTS as usize);
        assert_eq!(e.kind(), ErrorKind::RateLimited);
        assert_eq!(e.exit_code(), 3);
    }

    #[test]
    fn a_long_retry_after_is_reported_instead_of_waited_out() {
        let (url, seen) = stub(&[LIMITED_LONG, OK]);
        let e = Client::new(&url).refs().unwrap_err();
        assert!(e.to_string().contains("retry after 60s"), "{e}");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        // Kept, so a caller that tries again waits at least that long.
        assert_eq!(e.retry_after_ms(), Some(60_000));
        assert_eq!(e.to_json()["error"]["retry_after_ms"], 60_000);
    }

    #[test]
    fn a_limited_get_waits_the_retry_after_plus_some_jitter() {
        const LIMITED_1S: &str = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 1\r\n\
            content-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
        let (url, seen) = stub(&[LIMITED_1S, OK]);
        let (client, pauses) = recording(Client::new(&url));
        client.refs().unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        let pauses = pauses.lock().unwrap();
        assert_eq!(pauses.len(), 1);
        assert!(jittered_from(&pauses, Duration::from_secs(1)), "{pauses:?}");

        // Without the recorder the client really sleeps. Only the lower
        // bound is checked: a busy machine makes any sleep longer.
        let (url, seen) = stub(&[LIMITED_1S, OK]);
        let started = std::time::Instant::now();
        Client::new(&url).refs().unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        assert!(started.elapsed() >= Duration::from_secs(1));
    }

    /// A connection lost before the answer: what is safe to repeat is sent
    /// again, at most twice, and a write that is not is sent once.
    #[test]
    fn a_request_lost_with_its_connection_is_resent_only_if_repeatable() {
        const LOST: &str = "";
        const STORED: &str = "HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n";
        const MISSING: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
            content-length: 14\r\nconnection: close\r\n\r\n{\"missing\":[]}";
        let (url, seen) = stub(&[LOST, LOST, OK]);
        Client::new(&url).refs().unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 3);

        let (url, seen) = stub(&[LOST, LOST, LOST, OK]);
        let e = Client::new(&url).refs().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Unreachable, "{e}");
        assert_eq!(seen.load(Ordering::SeqCst), 3);

        let (url, seen) = stub(&[LOST, STORED]);
        let hash = Hash::of_blob(b"x");
        Client::new(&url).put_blob(&hash, b"x".to_vec()).unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 2);

        let (url, seen) = stub(&[LOST, MISSING]);
        assert!(Client::new(&url)
            .missing_blobs(vec![hash])
            .unwrap()
            .is_empty());
        assert_eq!(seen.load(Ordering::SeqCst), 2);

        let (url, seen) = stub(&[LOST, OK]);
        let land = LandRequest {
            changeset: ChangesetId(Hash::of_blob(b"c")),
            target_ref: "main".into(),
            create: None,
            land_id: None,
        };
        Client::new(&url).land(&land).unwrap_err();
        assert_eq!(seen.load(Ordering::SeqCst), 1, "a land is sent once");
    }

    /// A server that reads each request, sends `head` (maybe nothing) and
    /// then holds the connection open without another byte.
    fn stalling_stub(head: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = [0u8; 4096];
                let _ = conn.read(&mut buf);
                let _ = conn.write_all(head.as_bytes());
                held.push(conn);
            }
        });
        url
    }

    #[test]
    fn small_reads_get_a_minute_and_the_rest_keep_five() {
        let client = Client::new("http://127.0.0.1:1/base");
        let limit = |method: reqwest::Method, path: &str| {
            let mut req = client
                .http
                .request(method, client.url(path))
                .build()
                .unwrap();
            limit_of(&mut req)
        };
        let get = |path: &str| limit(reqwest::Method::GET, path);
        // Paths as the client methods build them: a ref keeps its `/`.
        let r = enc("review/x");
        for small in [
            "/v1/refs".to_string(),
            format!("/v1/refs/{r}"),
            format!("/v1/refs/{}", enc("main")),
            format!("/v1/refs/{r}/checks"),
            "/v1/reflog?limit=20".to_string(),
            format!("/v1/reflog/{r}?limit=20"),
            format!("/v1/resolve/{}", enc("review/x~2")),
            format!("/v1/resolve-prefix/{}", enc("ab12")),
            "/v1/whoami".to_string(),
            "/v1/health".to_string(),
            "/v1/changesets/abc/reviews".to_string(),
            "/v1/changesets/abc/checks?ref=main".to_string(),
            "/v1/review-requests?state=open".to_string(),
            "/v1/review-requests/7".to_string(),
            "/v1/notes?path=a".to_string(),
            "/v1/sessions/3".to_string(),
            "/v1/log/abc?limit=50".to_string(),
            "/v1/log/abc?limit=1000&after=x".to_string(),
        ] {
            assert_eq!(get(&small), SMALL_READ_TIMEOUT, "{small}");
        }
        for large in [
            "/v1/changesets/abc".to_string(),
            "/v1/changesets/abc/review-status?ref=main".to_string(),
            "/v1/merge-base?a=x&b=y".to_string(),
            "/v1/files/abc?prefix=src".to_string(),
            "/v1/tree/abc".to_string(),
            "/v1/file/abc?path=a".to_string(),
            "/v1/diff?from=a&to=b".to_string(),
            "/v1/blame/abc?path=a".to_string(),
            "/v1/search/abc?q=x".to_string(),
            "/v1/blobs/abc".to_string(),
            "/v1/log/abc".to_string(),
            "/v1/log/abc?limit=10000".to_string(),
            "/v1/log/abc?limit=50&path=src".to_string(),
            "/v1/log/abc?limit=50&author=me".to_string(),
            "/v1/log/abc/lines?path=a".to_string(),
            "/v1/review-requests?wait=30".to_string(),
            "/v1/events?wait=30".to_string(),
            format!("/v1/refs/{r}/culprits"),
            format!("/v1/refs/{r}/overlaps"),
        ] {
            assert_eq!(get(&large), REQUEST_TIMEOUT, "{large}");
        }
        // Writes keep the long limit; a request's own limit wins.
        assert_eq!(limit(reqwest::Method::POST, "/v1/land"), REQUEST_TIMEOUT);
        let put = format!("/v1/refs/{r}");
        assert_eq!(limit(reqwest::Method::POST, &put), REQUEST_TIMEOUT);
        let mut own = client
            .http
            .get(client.url("/v1/refs"))
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        assert_eq!(limit_of(&mut own), Duration::from_secs(2));
        // A request sent again after a 429 or 503 is a clone: it keeps the
        // limit set on the first.
        let mut first = client.http.get(client.url("/v1/refs")).build().unwrap();
        limit_of(&mut first);
        let again = first.try_clone().unwrap();
        assert_eq!(again.timeout(), Some(&SMALL_READ_TIMEOUT));
    }

    #[test]
    fn a_timeout_names_the_limit_that_passed() {
        let url = stalling_stub("");
        let e = Client::new(&url)
            .get_ref_once("main", Duration::from_millis(300))
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Timeout, "{e}");
        let hint = e.hint().unwrap_or_default();
        assert!(
            hint.contains(
                "did not answer within 0.3s (this request's limit); run the command again"
            ),
            "{hint}"
        );
        // A read changes nothing; only a write may have taken effect.
        assert!(!hint.contains("taken effect"), "{hint}");
        let write = timeout_hint(false, REQUEST_TIMEOUT, false);
        assert!(
            write.contains(
                "within 300s (this request's limit); the request may or may not have \
                 taken effect, so run the command again"
            ),
            "{write}"
        );
        let connect = timeout_hint(true, REQUEST_TIMEOUT, false);
        assert!(
            connect.contains("within 10s (the connect limit), so nothing was sent")
                && connect.contains("run the command again"),
            "{connect}"
        );
        assert!(timeout_hint(false, SMALL_READ_TIMEOUT, true).contains("within 60s"));
    }

    /// A helper dropped while running counts as left behind until it
    /// ends, whichever side lets go first and however the two interleave;
    /// the count never wraps below zero.
    #[test]
    fn a_dropped_download_helper_is_counted_until_it_ends() {
        use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering::SeqCst};
        static C: AtomicUsize = AtomicUsize::new(0);
        let pair = || {
            let state = Arc::new(AtomicU8::new(RUNNING));
            (Helper(state.clone(), &C), Finished(state, &C))
        };
        let (h, f) = pair();
        drop(h);
        assert_eq!(C.load(SeqCst), 1, "dropped while running");
        drop(f);
        assert_eq!(C.load(SeqCst), 0, "back once it ended");
        let (h, f) = pair();
        drop(f);
        drop(h);
        assert_eq!(C.load(SeqCst), 0, "ended first: never counted");
        let (h, f) = pair();
        h.finish();
        drop(h);
        drop(f);
        assert_eq!(C.load(SeqCst), 0, "finished: not left behind");
        for _ in 0..2000 {
            let (h, f) = pair();
            let t = std::thread::spawn(move || drop(f));
            drop(h);
            t.join().unwrap();
            assert!(C.load(SeqCst) <= 1);
        }
        assert_eq!(C.load(SeqCst), 0);
    }

    #[test]
    fn a_stalled_blob_download_times_out_within_its_own_limit() {
        let h = Hash::of_blob(b"x");
        for head in [
            "", // no answer at all
            "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\n\
             content-length: 100\r\n\r\npartial",
        ] {
            let url = stalling_stub(head);
            let started = std::time::Instant::now();
            let c = Client::new(&url);
            let req = c.http.get(c.url(&format!("/v1/blobs/{h}")));
            let ms = Duration::from_millis(300);
            let e = c
                .download_with(req, "blob x", (ms, ms), &mut |_| Ok(()))
                .unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Timeout, "{head:?}: {e}");
            assert!(e.is_retryable());
            assert!(started.elapsed() < Duration::from_secs(5), "{head:?}");
        }
    }

    #[test]
    fn a_body_over_the_servers_cap_says_which_limit_and_is_not_retried() {
        const TOO_LARGE: &str = "HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/json\r\n\
            content-length: 104\r\nconnection: close\r\n\r\n\
            {\"error\":\"request body exceeds the limit of 268435456 bytes for a blob upload (server --max-blob-bytes)\"}";
        let (url, seen) = stub(&[TOO_LARGE, OK]);
        let h = Hash::of_blob(b"x");
        let e = Client::new(&url).put_blob(&h, b"x".to_vec()).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::User, "{e}");
        assert!(e.to_string().contains("268435456 bytes"), "{e}");
        assert!(e.hint().unwrap().contains("--max-blob-bytes"), "{e:?}");
        assert!(!e.is_retryable());
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_busy_blob_upload_is_retried_a_bounded_number_of_times() {
        const BUSY: &str = "HTTP/1.1 503 Service Unavailable\r\nretry-after: 0\r\n\
            content-type: application/json\r\ncontent-length: 17\r\nconnection: close\r\n\r\n\
            {\"error\":\"busy!\"}";
        const BARE_503: &str = "HTTP/1.1 503 Service Unavailable\r\n\
            content-type: application/json\r\ncontent-length: 17\r\nconnection: close\r\n\r\n\
            {\"error\":\"down!\"}";
        const NO_CONTENT: &str =
            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let h = Hash::of_blob(b"x");
        let (url, seen) = stub(&[BUSY, BUSY, NO_CONTENT]);
        Client::new(&url).put_blob(&h, b"x".to_vec()).unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 3);

        // At most three tries in all.
        let (url, seen) = stub(&[BUSY]);
        let e = Client::new(&url).put_blob(&h, b"x".to_vec()).unwrap_err();
        assert!(e.to_string().contains("busy!"), "{e}");
        assert_eq!(seen.load(Ordering::SeqCst), BLOB_BUSY_ATTEMPTS as usize);

        // A 503 that names no pause is not retried, nor is any other write.
        let (url, seen) = stub(&[BARE_503, NO_CONTENT]);
        assert!(Client::new(&url).put_blob(&h, b"x".to_vec()).is_err());
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        let (url, seen) = stub(&[BUSY, OK]);
        assert!(Client::new(&url)
            .create_changeset(&Changeset {
                parents: vec![],
                author: "a".into(),
                timestamp: 0,
                message: String::new(),
                changes: Default::default(),
                extra: Default::default(),
            })
            .is_err());
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn extra_headers_parse_and_reject_without_quoting() {
        let h = parse_extra_headers(
            "CF-Access-Client-Id: id.access\r\n\n  CF-Access-Client-Secret :s3cr:et\nX-A: 1\nX-A: 2\n",
        )
        .unwrap();
        assert_eq!(h["cf-access-client-id"], "id.access");
        assert_eq!(h["cf-access-client-secret"], "s3cr:et");
        assert!(h["cf-access-client-secret"].is_sensitive());
        assert_eq!(h.get_all("x-a").iter().count(), 2);
        assert!(parse_extra_headers("").unwrap().is_empty());
        for (text, line) in [
            ("X-Ok: 1\nsecretvalue", 2),
            ("Bad Name: secretvalue", 1),
            ("X-Empty:  ", 1),
            ("X-Ctl: secret\u{7f}value", 1),
        ] {
            let e = parse_extra_headers(text).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::User);
            let msg = e.to_string();
            assert!(
                msg.contains(&format!("LEEP_EXTRA_HEADERS line {line}")),
                "{msg}"
            );
            assert!(!msg.contains("secret"), "{msg}");
        }
    }

    /// Extra headers go out on every request beside the token; malformed
    /// ones fail every request as a user error, sending nothing.
    #[test]
    fn extra_headers_are_sent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = conn.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            let _ = conn.write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
            let _ = tx.send(String::from_utf8_lossy(&got).to_lowercase());
        });
        let c = Client::with_headers(&url, Some("t"), Some("CF-Access-Client-Id: abc\nX-Two: 2"));
        let _ = c.refs();
        let req = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(req.contains("\r\ncf-access-client-id: abc\r\n"), "{req}");
        assert!(req.contains("\r\nx-two: 2\r\n"), "{req}");
        assert!(req.contains("\r\nauthorization: bearer t\r\n"), "{req}");

        let e = Client::with_headers(&url, None, Some("nonsense"))
            .refs()
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::User);
        assert!(e.to_string().contains("LEEP_EXTRA_HEADERS line 1"), "{e}");
    }

    #[test]
    fn an_expired_token_is_named_as_such() {
        const EXPIRED: &str = "HTTP/1.1 401 Unauthorized\r\nwww-authenticate: Bearer\r\n\
            content-type: application/json\r\ncontent-length: 93\r\nconnection: close\r\n\r\n\
            {\"error\":\"authentication required: token expired at 2020-01-01T00:00:00Z; ask for a new one\"}";
        let (url, _) = stub(&[EXPIRED]);
        let e = Client::with_token(&url, Some("t")).refs().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Auth);
        assert!(e.to_string().contains("expired at 2020-01-01"), "{e}");
        assert!(e.hint().unwrap().contains("leep auth login"), "{e:?}");
        // Any other 401 keeps the fixed text.
        let (url, _) = stub(&[EXPIRED.replace("token expired", "token unknown").leak()]);
        let e = Client::with_token(&url, Some("t")).refs().unwrap_err();
        assert!(e.to_string().contains("rejected the token"), "{e}");
    }

    #[test]
    fn a_revoked_token_is_named_as_such() {
        let body = r#"{"error":"authentication required: this token was revoked; run `leep auth login`","code":"token_revoked"}"#;
        let answer = format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let (url, _) = stub(&[answer.leak()]);
        let e = Client::with_token(&url, Some("t")).refs().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Auth);
        assert!(e.to_string().contains("this token was revoked"), "{e}");
        assert!(e.hint().unwrap().contains("leep whoami"), "{e:?}");
    }

    /// A spawned identity's expired or revoked token is renewed by its
    /// spawner, not by `leep auth login`, which would log in as a person.
    #[test]
    fn a_spawned_identitys_dead_token_points_at_its_spawner() {
        for (code, what) in [
            ("token_expired", "token expired at 2020-01-01T00:00:00Z"),
            ("token_revoked", "this token was revoked"),
        ] {
            let body = format!(
                r#"{{"error":"authentication required: {what}; orch/c4 is a spawned identity: ask orch, which spawned it, for a new token (`leep agent spawn c4`)","code":"{code}"}}"#
            );
            let answer = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let (url, _) = stub(&[answer.leak()]);
            let e = Client::with_token(&url, Some("t")).refs().unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Auth);
            assert!(e.to_string().contains("ask orch"), "{e}");
            let hint = e.hint().unwrap();
            assert!(hint.contains("leep agent spawn"), "{hint}");
            assert!(!hint.contains("log in again"), "{hint}");
        }
    }

    /// An edge proxy answers anonymous requests with an empty 404; that is
    /// a missing token, not a missing revision.
    #[test]
    fn a_bare_404_without_a_token_is_an_auth_error() {
        const BARE: &str =
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let (url, _) = stub(&[BARE]);
        let e = Client::with_token(&url, None).refs().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Auth);
        assert!(e.to_string().contains("no token was sent"), "{e}");
        assert!(e.hint().unwrap().contains("leep auth login"), "{e:?}");
        // With a token it stays "not found", but points at the URL.
        let (url, _) = stub(&[BARE]);
        let e = Client::with_token(&url, Some("t")).refs().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound);
        assert!(e.hint().unwrap().contains("server URL"), "{e:?}");
        // leep-server's own 404 is untouched, token or not.
        const OWN: &str = "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\n\
            content-length: 48\r\nconnection: close\r\n\r\n\
            {\"error\":\"ref x not found\",\"code\":\"not_found\"}  ";
        let (url, _) = stub(&[OWN]);
        let e = Client::with_token(&url, None).refs().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound);
        assert!(e.to_string().contains("ref x not found"), "{e}");
        assert!(e.hint().is_none(), "{e:?}");
    }

    #[test]
    fn an_expired_token_is_known_by_its_code() {
        const CODED: &str = "HTTP/1.1 401 Unauthorized\r\nwww-authenticate: Bearer\r\n\
            content-type: application/json\r\ncontent-length: 59\r\nconnection: close\r\n\r\n\
            {\"error\":\"token is past its expiry\",\"code\":\"token_expired\"}";
        let (url, _) = stub(&[CODED]);
        let e = Client::with_token(&url, Some("t")).refs().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Auth);
        assert_eq!(e.server_code(), Some("token_expired"));
        assert!(e.to_string().contains("past its expiry"), "{e}");
        assert!(e.hint().unwrap().contains("leep auth login"), "{e:?}");
        // A code other than token_expired wins over the message text.
        const UNKNOWN: &str = "HTTP/1.1 401 Unauthorized\r\nwww-authenticate: Bearer\r\n\
            content-type: application/json\r\ncontent-length: 52\r\nconnection: close\r\n\r\n\
            {\"error\":\"token expired at x\",\"code\":\"unauthorized\"}";
        let (url, _) = stub(&[UNKNOWN]);
        let e = Client::with_token(&url, Some("t")).refs().unwrap_err();
        assert!(e.to_string().contains("rejected the token"), "{e}");
        // Not expired, so the next step is to see which token was sent.
        assert!(e.hint().unwrap().contains("leep whoami"), "{e:?}");
    }

    #[test]
    fn writes_are_never_retried() {
        let (url, seen) = stub(&[LIMITED_NOW, OK]);
        let h = Hash::of_blob(b"x");
        let e = Client::new(&url).put_blob(&h, b"x".to_vec()).unwrap_err();
        assert!(e.to_string().contains("rate limit exceeded"), "{e}");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_request_timeout_is_a_server_error_and_is_not_retried() {
        const TIMED_OUT: &str = "HTTP/1.1 408 Request Timeout\r\ncontent-length: 0\r\n\
            connection: close\r\n\r\n";
        let (url, seen) = stub(&[TIMED_OUT, OK]);
        let e = Client::new(&url)
            .land(&LandRequest {
                changeset: ChangesetId(Hash::of_blob(b"x")),
                target_ref: "main".into(),
                create: None,
                land_id: None,
            })
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Timeout, "{e}");
        assert_eq!(e.exit_code(), 3, "{e}");
        assert!(e.to_string().contains("run the command again"), "{e}");
        assert_eq!(seen.load(Ordering::SeqCst), 1, "a write is never resent");
    }

    /// Waits, at most a minute, until `lines` has a first entry: a busy
    /// machine may run the note's thread late, so no fixed sleep is enough.
    fn first_line(lines: &Arc<Mutex<Vec<Duration>>>) {
        let started = std::time::Instant::now();
        while lines.lock().unwrap().is_empty() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "never said in a minute"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_wait_note_says_each_interval_once_among_requests() {
        let said: Arc<Mutex<Option<std::time::Instant>>> = Arc::default();
        let lines: Arc<Mutex<Vec<Duration>>> = Arc::default();
        let every = Duration::from_millis(100);
        let note = |lines: &Arc<Mutex<Vec<Duration>>>| {
            let lines = lines.clone();
            WaitNote::start(Duration::ZERO, every, said.clone(), false, move |w| {
                lines.lock().unwrap().push(w)
            })
        };
        // An answer before the first interval says nothing (an interval
        // no busy machine reaches between the start and the drop).
        let early: Arc<Mutex<Vec<Duration>>> = Arc::default();
        let seen = early.clone();
        drop(WaitNote::start(
            Duration::ZERO,
            Duration::from_secs(60),
            Arc::default(),
            false,
            move |w| seen.lock().unwrap().push(w),
        ));
        assert!(early.lock().unwrap().is_empty());
        // Two requests waiting together say it once an interval: at most
        // one line per half interval that really passed, however slow the
        // machine.
        let started = std::time::Instant::now();
        let (a, b) = (note(&lines), note(&lines));
        first_line(&lines);
        drop((a, b));
        let most = started.elapsed().as_millis() / (every.as_millis() / 2);
        let n = lines.lock().unwrap().len();
        assert!(n >= 1 && n as u128 <= most, "{n} lines, at most {most}");
        assert!(lines.lock().unwrap()[0] >= every);
        assert_eq!(
            wait_line("http://h", Duration::from_secs(20), REQUEST_TIMEOUT),
            "still waiting for http://h to answer (20s so far; this request gives up at 300s)"
        );
    }

    /// Off a terminal the line is said once for the whole command: not
    /// again by the same request, nor by a later one.
    #[test]
    fn off_a_terminal_a_wait_is_said_once() {
        let said: Arc<Mutex<Option<std::time::Instant>>> = Arc::default();
        let lines: Arc<Mutex<Vec<Duration>>> = Arc::default();
        let every = Duration::from_millis(20);
        let note = |lines: &Arc<Mutex<Vec<Duration>>>| {
            let lines = lines.clone();
            WaitNote::start(Duration::ZERO, every, said.clone(), true, move |w| {
                lines.lock().unwrap().push(w)
            })
        };
        let first = note(&lines);
        first_line(&lines);
        std::thread::sleep(every * 5);
        drop(first);
        let later = note(&lines);
        std::thread::sleep(every * 5);
        drop(later);
        assert_eq!(lines.lock().unwrap().len(), 1);
        // A client that said it starts no more notes off a terminal.
        let client = Client::new("http://127.0.0.1:1").with_busy_notes(true);
        let get = |path: &str| client.http.get(client.url(path)).build().unwrap();
        *client.wait_said.lock().unwrap() = Some(std::time::Instant::now());
        assert!(client.wait_note_on(&get("/v1/refs"), false).is_none());
        assert!(client.wait_note_on(&get("/v1/refs"), true).is_some());
    }

    /// A long poll asks the server to hold it: nothing is said while it
    /// waits as asked, and only after that.
    #[test]
    fn a_long_poll_says_nothing_while_it_waits_as_asked() {
        let url = |q: &str| reqwest::Url::parse(&format!("http://h/v1/events?{q}")).unwrap();
        assert_eq!(asked_hold(&url("wait=30.000")), Duration::from_secs(30));
        assert_eq!(asked_hold(&url("for=me&wait=5")), Duration::from_secs(5));
        assert_eq!(asked_hold(&url("limit=5")), Duration::ZERO);
        assert_eq!(asked_hold(&url("wait=soon")), Duration::ZERO);
        assert_eq!(asked_hold(&url("wait=-1")), Duration::ZERO);
        let lines: Arc<Mutex<Vec<Duration>>> = Arc::default();
        let every = Duration::from_millis(50);
        let hold = Duration::from_millis(300);
        let seen = lines.clone();
        let note = WaitNote::start(hold, every, Arc::default(), false, move |w| {
            seen.lock().unwrap().push(w)
        });
        first_line(&lines);
        drop(note);
        let lines = lines.lock().unwrap();
        assert!(!lines.is_empty(), "never said after the hold");
        assert!(lines[0] >= hold + every, "{:?}", lines[0]);
        // Under `--json` (no busy notes), or for a blob, no note is
        // started at all; off a terminal one is, said once.
        let client = Client::new("http://127.0.0.1:1").with_busy_notes(true);
        let get = |path: &str| client.http.get(client.url(path)).build().unwrap();
        assert!(client.wait_note_on(&get("/v1/refs"), false).is_some());
        assert!(client.wait_note_on(&get("/v1/blobs/x"), true).is_none());
        assert!(client.wait_note_on(&get("/v1/refs"), true).is_some());
        let quiet_client = Client::new("http://127.0.0.1:1");
        assert!(quiet_client.wait_note_on(&get("/v1/refs"), true).is_none());
        // Answered during the hold: nothing, and the drop does not wait.
        let started = std::time::Instant::now();
        let quiet: Arc<Mutex<Vec<Duration>>> = Arc::default();
        let seen = quiet.clone();
        drop(WaitNote::start(
            Duration::from_secs(30),
            every,
            Arc::default(),
            false,
            move |w| seen.lock().unwrap().push(w),
        ));
        assert!(quiet.lock().unwrap().is_empty());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_land_with_a_land_id_is_resent_after_a_timeout() {
        const TIMED_OUT: &str = "HTTP/1.1 408 Request Timeout\r\ncontent-length: 0\r\n\
            connection: close\r\n\r\n";
        let id = ChangesetId(Hash::of_blob(b"x"));
        let body = format!(
            "{{\"status\":\"landed\",\"landed\":\"{id}\",\"rebased\":false,\"attempts\":1}}"
        );
        let landed: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        );
        let req = LandRequest {
            changeset: id,
            target_ref: "main".into(),
            create: None,
            land_id: Some(new_land_id()),
        };
        let (url, seen) = stub(&[TIMED_OUT, TIMED_OUT, landed]);
        let resp = Client::new(&url).land_resending(&req).unwrap();
        assert!(matches!(resp, LandResponse::Landed { landed, .. } if landed == id));
        assert_eq!(seen.load(Ordering::SeqCst), 3);

        // Without an id a resend could land twice: sent once.
        let (url, seen) = stub(&[TIMED_OUT, landed]);
        let req = LandRequest {
            land_id: None,
            ..req
        };
        let e = Client::new(&url).land_resending(&req).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Timeout);
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_ne!(new_land_id(), new_land_id());

        // A land with conflicts is an answer: sent once.
        let body = format!("{{\"status\":\"conflicts\",\"onto\":\"{id}\",\"conflicts\":[]}}");
        let conflicts: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        );
        let (url, seen) = stub(&[conflicts, landed]);
        let req = LandRequest {
            land_id: Some(new_land_id()),
            ..req
        };
        let resp = Client::new(&url).land_resending(&req).unwrap();
        assert!(matches!(resp, LandResponse::Conflicts { .. }));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn search_flags_become_params() {
        let q = SearchQuery {
            query: "a b".into(),
            ..Default::default()
        };
        assert_eq!(q.params(), [("q", "a b".to_string())]);
        let q = SearchQuery {
            query: "x".into(),
            regex: true,
            ignore_case: true,
            path: Some("src".into()),
            glob: Some("**/*.rs".into()),
            limit: Some(7),
            after: Some("c1".into()),
        };
        assert_eq!(
            q.params(),
            [
                ("q", "x".to_string()),
                ("regex", "true".to_string()),
                ("i", "true".to_string()),
                ("path", "src".to_string()),
                ("glob", "**/*.rs".to_string()),
                ("limit", "7".to_string()),
                ("after", "c1".to_string()),
            ]
        );
    }

    /// A `.` or `..` part would move the request to another path, which
    /// encoding cannot stop (`%2e%2e` is a dot segment too).
    #[test]
    fn dot_segments_are_found() {
        for s in ["..", ".", "a/../main", "../x", "a/.", "x/./y"] {
            assert!(dot_segment(s, false), "{s}");
        }
        for s in ["a..b", "...", ".x", "a/.b/c", "main~1", "a//b"] {
            assert!(!dot_segment(s, false), "{s}");
        }
        assert!(dot_segment("..", true) && dot_segment(".", true));
        assert!(
            !dot_segment("a/..", true),
            "one segment once `/` is encoded"
        );
        let u = reqwest::Url::parse("http://h/v1/resolve/%2e%2e/x").unwrap();
        assert_eq!(u.path(), "/v1/x", "why encoding is no answer");
    }

    #[test]
    fn encodes_paths() {
        assert_eq!(enc("team/x y"), "team/x%20y");
        assert_eq!(enc("main"), "main");
    }

    fn shed(retry_after: u32) -> String {
        reply(
            "503 Service Unavailable",
            &format!("retry-after: {retry_after}\r\nleep-refused: read-class\r\n"),
            r#"{"error":"server busy: all 1 of this server's search permits are in use (--read-concurrency); nothing was done, retry after 1s","code":"unavailable"}"#,
        )
    }

    fn found() -> String {
        reply(
            "200 OK",
            "",
            r#"{"matches":[{"path":"a.txt","line_number":1,"line":"needle"}],"truncated":false}"#,
        )
    }

    fn search_query() -> SearchQuery {
        SearchQuery {
            query: "needle".into(),
            ..SearchQuery::default()
        }
    }

    #[test]
    fn a_shed_search_is_retried_until_it_is_admitted() {
        let (url, heads) = recording_stub(vec![shed(0), shed(0), found()]);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let got = Client::new(&url).search(&id, &search_query()).unwrap();
        assert_eq!(got.matches.len(), 1);
        assert_eq!(heads.lock().unwrap().len(), 3);
    }

    #[test]
    fn a_shed_search_waits_the_retry_after_plus_some_jitter() {
        let (url, heads) = recording_stub(vec![shed(1), found()]);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let (client, pauses) = recording(Client::new(&url));
        client.search(&id, &search_query()).unwrap();
        assert_eq!(heads.lock().unwrap().len(), 2);
        let pauses = pauses.lock().unwrap();
        assert_eq!(pauses.len(), 1);
        assert!(jittered_from(&pauses, Duration::from_secs(1)), "{pauses:?}");
    }

    /// A command says once that it is retrying a refused read, and not
    /// under `--json`.
    #[test]
    fn a_retried_shed_is_said_once_per_command() {
        use std::sync::atomic::Ordering;
        let (url, _) = recording_stub(vec![shed(0), shed(0), found(), shed(0), found()]);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let client = Client::new(&url).with_busy_notes(true);
        client.search(&id, &search_query()).unwrap();
        assert!(client.busy_noted.load(Ordering::SeqCst));
        let again = client.clone();
        again.search(&id, &search_query()).unwrap();

        let (url, _) = recording_stub(vec![shed(0), found()]);
        let quiet = Client::new(&url);
        quiet.search(&id, &search_query()).unwrap();
        assert!(!quiet.busy_noted.load(Ordering::SeqCst));
        assert_eq!(
            busy_read_line("search at its limit", Duration::from_millis(1200)),
            "server busy (search at its limit); trying again in 1.2s"
        );
        assert_eq!(
            land_refused_line(
                "main",
                Duration::from_millis(1300),
                Duration::from_millis(4500),
                ADMISSION_WAIT
            ),
            "\"main\" is busy, so the land was not admitted (nothing was done); \
             trying again in 1.3s (4.5s of 300s waited)"
        );
    }

    #[test]
    fn jitter_adds_up_to_half_the_wait() {
        let wait = Duration::from_secs(2);
        let waits: Vec<Duration> = (0..200).map(|_| jittered(wait)).collect();
        assert!(waits.iter().all(|w| *w >= wait && *w <= wait.mul_f64(1.5)));
        assert!(waits.iter().any(|w| *w != waits[0]), "the waits vary");
        assert_eq!(jittered(Duration::MAX), Duration::MAX);
    }

    #[test]
    fn a_search_shed_on_every_try_is_reported_as_a_retryable_refusal() {
        let (url, heads) = recording_stub(vec![shed(0)]);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let e = Client::new(&url).search(&id, &search_query()).unwrap_err();
        assert_eq!(heads.lock().unwrap().len(), MAX_ATTEMPTS as usize);
        assert_eq!(e.kind(), ErrorKind::Server);
        assert_eq!(e.exit_code(), crate::error::exit::SERVER);
        assert!(e.is_retryable());
        assert_eq!(e.refused(), Some("read-class"));
        assert_eq!(e.server_code(), Some("unavailable"));
        assert!(e.message().contains("server busy"), "{}", e.message());
        assert!(e.hint().unwrap().contains("again"), "{e:?}");
        assert_eq!(e.to_json()["error"]["refused"], "read-class");
    }

    #[test]
    fn a_shed_with_a_long_retry_after_is_reported_instead_of_waited_out() {
        let (url, heads) = recording_stub(vec![shed(60), found()]);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let e = Client::new(&url).search(&id, &search_query()).unwrap_err();
        assert_eq!(heads.lock().unwrap().len(), 1);
        assert_eq!(e.refused(), Some("read-class"));
        assert_eq!(e.retry_after_ms(), Some(60_000));
    }

    /// `leep search` next to a swarm: refused on every quick try of the
    /// first read, it is asked again and answers.
    #[test]
    fn a_read_resent_after_a_shed_answers_once_the_server_has_room() {
        let mut answers = vec![shed(0); MAX_ATTEMPTS as usize + 1];
        answers.push(found());
        let (url, heads) = recording_stub(answers);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let c = Client::new(&url);
        c.read_resending("searching", || c.search(&id, &search_query()))
            .unwrap();
        assert_eq!(heads.lock().unwrap().len(), MAX_ATTEMPTS as usize + 2);

        // Bounded: a server that never has room is reported.
        let (url, heads) = recording_stub(vec![shed(0)]);
        let c = Client::new(&url);
        let e = c
            .read_resending("searching", || c.search(&id, &search_query()))
            .unwrap_err();
        assert_eq!(e.refused(), Some("read-class"));
        assert_eq!(
            heads.lock().unwrap().len(),
            (MAX_ATTEMPTS * (READ_RESENDS + 1)) as usize
        );

        // Neither a long stated pause nor a client without refusal retries
        // waits.
        let (url, heads) = recording_stub(vec![shed(60), found()]);
        let c = Client::new(&url);
        assert!(c
            .read_resending("searching", || c.search(&id, &search_query()))
            .is_err());
        assert_eq!(heads.lock().unwrap().len(), 1);
        let (url, heads) = recording_stub(vec![shed(0), found()]);
        let c = Client::new(&url).with_refusal_retries(false);
        assert!(c
            .read_resending("searching", || c.search(&id, &search_query()))
            .is_err());
        assert_eq!(heads.lock().unwrap().len(), 1);
    }

    /// The answer when the bodies in flight are at the server's limit; it
    /// comes before the handler of any route.
    fn full() -> String {
        reply(
            "503 Service Unavailable",
            "retry-after: 1\r\nleep-refused: body-budget\r\n",
            r#"{"error":"server busy: the request bodies in flight are at this server's limit; retry after 1s","code":"unavailable"}"#,
        )
    }

    /// The same for the bodies of one token, which a fleet may share.
    fn full_for_the_token() -> String {
        reply(
            "429 Too Many Requests",
            "retry-after: 1\r\nleep-refused: body-budget\r\n",
            r#"{"error":"too many request bodies in flight for this token; retry after 1s","code":"rate_limited"}"#,
        )
    }

    fn a_change() -> Changeset {
        Changeset {
            parents: vec![],
            author: "a".into(),
            timestamp: 1,
            message: "m".into(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }

    /// The requests of a commit, a checkout and a land.
    #[allow(clippy::type_complexity)]
    fn requests_of_a_commit() -> Vec<(&'static str, String, Box<dyn Fn(&Client) -> Result<()>>)> {
        let h = Hash::of_blob(b"x");
        let id = a_change().id();
        let created = reply("200 OK", "", &format!(r#"{{"id":"{id}"}}"#));
        let squashed = reply(
            "200 OK",
            "",
            &format!(r#"{{"id":"{id}","squash_of":"{id}"}}"#),
        );
        vec![
            (
                "GET /v1/refs",
                reply("200 OK", "", r#"{"refs":{}}"#),
                Box::new(|c| c.refs().map(|_| ())),
            ),
            (
                "POST /v1/blobs/missing",
                reply("200 OK", "", r#"{"missing":[]}"#),
                Box::new(move |c| c.missing_blobs(vec![h]).map(|_| ())),
            ),
            (
                "POST /v1/changesets",
                created,
                Box::new(|c| c.create_changeset(&a_change()).map(|_| ())),
            ),
            (
                "POST /v1/changesets?squash_of=",
                squashed,
                Box::new(move |c| c.create_squash(&a_change(), id).map(|_| ())),
            ),
            (
                "POST /v1/changesets/",
                reply("200 OK", "", r#"{"key_id":"k","name":"n"}"#),
                Box::new(move |c| {
                    let signed = AddSignatureRequest {
                        public_key: "p".into(),
                        signature: "s".into(),
                    };
                    c.add_signature(&id, &signed).map(|_| ())
                }),
            ),
            (
                "POST /v1/refs/",
                reply("200 OK", "", r#"{"ok":true,"current":null}"#),
                Box::new(move |c| {
                    let moved = CasRefRequest {
                        expected: None,
                        new: Some(id),
                        operation: None,
                        message: None,
                    };
                    c.cas_ref("work", &moved).map(|_| ())
                }),
            ),
        ]
    }

    /// In a crowd a commit is refused as often as a land, and waits as long:
    /// far more than the tries of a shed search.
    #[test]
    fn what_a_commit_sends_waits_for_room_in_the_body_budget() {
        for (what, ok, ask) in requests_of_a_commit() {
            let mut answers = vec![full(); 10];
            answers.extend(vec![full_for_the_token(); 10]);
            answers.push(ok);
            let (url, seen) = body_stub(answers);
            let (client, pauses) = recording(Client::new(&url));
            ask(&client).unwrap_or_else(|e| panic!("{what}: {e:?}"));
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 21, "{what}");
            let asked = what.to_lowercase();
            assert!(seen[0].0.starts_with(&asked), "{what}: {}", seen[0].0);
            assert!(seen
                .iter()
                .all(|r| (&r.0, &r.1) == (&seen[0].0, &seen[0].1)));
            let pauses = pauses.lock().unwrap();
            assert!(jittered_from(&pauses, Duration::from_secs(1)), "{pauses:?}");
        }
    }

    /// An upload waits for room like any request of a commit, but not for a
    /// caller that waits itself. A client that must not wait keeps the few
    /// short tries an upload always had.
    #[test]
    fn an_upload_refused_for_the_body_budget_waits_or_goes_back() {
        let h = Hash::of_blob(b"x");
        let put = |c: &Client| c.put_blob(&h, b"x".to_vec());
        let stored = "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let mut answers = vec![full(); 10];
        answers.extend(vec![full_for_the_token(); 10]);
        answers.push(stored.to_string());
        let (url, seen) = body_stub(answers);
        put(&recording(Client::new(&url)).0).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 21);

        let (url, seen) = body_stub(vec![full(), full_for_the_token()]);
        let (client, pauses) = recording(Client::new(&url).returning_refused_uploads());
        assert_eq!(put(&client).unwrap_err().refused(), Some("body-budget"));
        let batch = client.put_blob_batch(b"x".to_vec(), Duration::from_secs(9));
        assert_eq!(batch.unwrap_err().refused(), Some("body-budget"));
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(pauses.lock().unwrap().is_empty());

        let (url, seen) = body_stub(vec![full()]);
        let client = Client::new(&url).with_refusal_retries(false);
        let (client, pauses) = recording(client.returning_refused_uploads());
        assert_eq!(put(&client).unwrap_err().refused(), Some("body-budget"));
        assert_eq!(seen.lock().unwrap().len(), BLOB_BUSY_ATTEMPTS as usize);
        assert!(pauses.lock().unwrap().iter().sum::<Duration>() <= BLOB_BUSY_WAIT);
    }

    /// [`Client::land_resending`] counts every refusal of a land: its wait
    /// must not come on top of another one below it.
    #[test]
    fn one_try_of_a_land_does_not_wait_for_room() {
        let (url, seen) = body_stub(vec![full()]);
        let (client, pauses) = recording(Client::new(&url));
        let e = client.land(&land_request(false)).unwrap_err();
        assert_eq!(e.refused(), Some("body-budget"));
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(pauses.lock().unwrap().is_empty());
    }

    /// Bounded like a refused land's wait, and the error says that nothing
    /// was done and what to do.
    #[test]
    fn a_wait_for_room_ends_and_says_that_nothing_was_done() {
        let twice = requests_of_a_commit().into_iter();
        for (i, (what, _, ask)) in twice.chain(requests_of_a_commit()).enumerate() {
            let of_the_token = i >= requests_of_a_commit().len();
            let (refusal, said) = if of_the_token {
                (full_for_the_token(), "for this token")
            } else {
                (full(), "server busy")
            };
            let (url, seen) = body_stub(vec![refusal]);
            let (client, pauses) = recording(Client::new(&url));
            let e = ask(&client).unwrap_err();
            let waited: Duration = pauses.lock().unwrap().iter().sum();
            assert!(waited <= ADMISSION_WAIT, "{what}: {waited:?}");
            // The tries count too.
            assert!(waited + Duration::from_secs(10) > ADMISSION_WAIT);
            let sent = seen.lock().unwrap().len();
            assert_eq!(sent, pauses.lock().unwrap().len() + 1, "{what}");
            assert_eq!(e.refused(), Some("body-budget"), "{what}");
            assert!(e.is_retryable(), "{what}");
            assert!(e.message().contains(said), "{what}: {e}");
            let hint = e.hint().unwrap();
            assert!(hint.contains("s and did nothing"), "{what}: {hint}");
        }
        // A caller that wraps a read in waits of its own adds none.
        let (url, seen) = body_stub(vec![full()]);
        let (mut client, _) = recording(Client::new(&url));
        client.admission_wait = Duration::from_secs(3);
        let e = client.read_resending("asking", || client.refs());
        assert_eq!(e.unwrap_err().refused(), Some("body-budget"));
        assert!(seen.lock().unwrap().len() <= 4);
    }

    /// A server without room for an upload, seen through `whole`, a front
    /// that takes the body whole before it asks, or itself, which refuses at
    /// the head; `far` is the time there and back. The body bytes it took,
    /// and how many uploads.
    fn never_room(whole: bool, far: Duration) -> (String, Arc<Mutex<(u64, u32)>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let took = Arc::new(Mutex::new((0, 0)));
        let count = took.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let (mut conn, count) = (conn.unwrap(), count.clone());
                std::thread::spawn(move || {
                    let mut buf = vec![0u8; 1 << 16];
                    let mut got = Vec::new();
                    let end = loop {
                        if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                        let n = conn.read(&mut buf).unwrap();
                        assert!(n > 0, "the request ended early");
                        got.extend_from_slice(&buf[..n]);
                    };
                    if got.starts_with(b"GET") {
                        std::thread::sleep(far);
                        let ok = reply("200 OK", "", "\"ok\"");
                        conn.write_all(ok.as_bytes()).unwrap();
                        return;
                    }
                    let mut body = got.len() - end;
                    if whole {
                        let head = String::from_utf8_lossy(&got[..end]).to_lowercase();
                        let len = (head.lines()).find_map(|l| l.strip_prefix("content-length:"));
                        let len: usize = len.unwrap().trim().parse().unwrap();
                        while body < len {
                            body += conn.read(&mut buf).unwrap();
                        }
                        // The line's own time: a small question has a sixth
                        // of it to be answered on a loaded machine.
                        std::thread::sleep(Duration::from_millis(600));
                    }
                    // A new connection, its keys and the request.
                    std::thread::sleep(far * 3);
                    conn.write_all(full().as_bytes()).unwrap();
                    conn.shutdown(std::net::Shutdown::Write).unwrap();
                    {
                        let mut c = count.lock().unwrap();
                        *c = (c.0 + body as u64, c.1 + 1);
                    }
                    while conn.read(&mut buf).is_ok_and(|n| n > 0) {}
                });
            }
        });
        (url, took)
    }

    /// Through a front that takes a body whole before it asks the server
    /// (nginx, as installed), every refused try costs the whole file: it goes
    /// again a few times, not every second for minutes.
    #[test]
    fn a_front_that_takes_bodies_whole_does_not_get_a_large_file_over_and_over() {
        let (url, took) = never_room(true, Duration::ZERO);
        let (client, pauses) = recording(Client::new(&url));
        let data = vec![7; 4 << 20];
        let e = client.put_blob(&Hash::of_blob(&data), data).unwrap_err();
        assert_eq!(e.refused(), Some("body-budget"), "{e}");
        let (bytes, tries) = *took.lock().unwrap();
        assert_eq!(bytes, u64::from(tries) * (4 << 20));
        assert!((5..=14).contains(&tries), "{tries} tries, {bytes} bytes");
        let hint = e.hint().unwrap();
        assert!(hint.contains("in front of the server"), "{hint}");
        let waited: Duration = pauses.lock().unwrap().iter().sum();
        assert!(waited > ADMISSION_WAIT / 2 && waited <= ADMISSION_WAIT);
    }

    /// The server itself refuses at the head, so a file goes again every
    /// second or so, on a line of 200 ms there and back too: there a refusal
    /// takes longer than a small question, but only by a few round trips. A
    /// loaded machine has 600 ms more before one looks like a whole body.
    #[test]
    fn a_large_file_refused_at_its_head_goes_again_as_soon_as_a_small_one() {
        for (far, most) in [(0, 12), (200, 18)] {
            let far = Duration::from_millis(far);
            let (url, _) = never_room(false, far);
            let (mut client, pauses) = recording(Client::new(&url));
            client.admission_wait = Duration::from_secs(most);
            let data = vec![7; 8 << 20];
            let e = client.put_blob(&Hash::of_blob(&data), data).unwrap_err();
            assert_eq!(e.refused(), Some("body-budget"), "{e}");
            assert!(!e.hint().unwrap().contains("in front of"), "{far:?}");
            let pauses = pauses.lock().unwrap();
            assert!(jittered_from(&pauses, Duration::from_secs(1)), "{pauses:?}");
            assert!(pauses.len() >= 6, "{pauses:?}");
        }
    }

    /// The small question after a refused large body can take seconds of its
    /// own: they count toward the bound.
    #[test]
    fn the_question_after_a_refused_file_counts_as_waited() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let _ = conn.read(&mut [0; 1 << 12]);
                std::thread::sleep(Duration::from_millis(300));
                conn.write_all(reply("200 OK", "", "\"ok\"").as_bytes())
                    .unwrap();
            }
        });
        let client = Client::new(&url);
        let mut room = RoomWait::default();
        let sent = Sent {
            bytes: LARGE_BODY,
            took: Duration::from_millis(200),
        };
        assert!(!client.body_went_out(sent, &mut room));
        assert!(room.waited >= Duration::from_millis(300), "{room:?}");
        // One that is not asked costs nothing.
        let small = Sent { bytes: 1, ..sent };
        let before = room.waited;
        assert!(!client.body_went_out(small, &mut room));
        assert_eq!(room.waited, before);
    }

    /// A pause no client would wait for, however large the number, is
    /// reported and not waited: by a commit's requests, by a read and by a
    /// land.
    #[test]
    fn a_huge_retry_after_is_reported() {
        // In milliseconds the second would wrap to less than a second.
        for secs in [u64::MAX, 18_446_744_073_709_552] {
            let refused =
                || full().replace("retry-after: 1\r\n", &format!("retry-after: {secs}\r\n"));
            assert_ne!(refused(), full());
            for (what, _, ask) in requests_of_a_commit() {
                let (url, seen) = body_stub(vec![refused()]);
                let (client, pauses) = recording(Client::new(&url));
                let e = ask(&client).unwrap_err();
                assert_eq!(seen.lock().unwrap().len(), 1, "{what}");
                assert!(pauses.lock().unwrap().is_empty(), "{what}");
                assert!(e.retry_after_ms() > Some(1 << 40), "{what}: {e:?}");
            }
            let (url, seen) = body_stub(vec![refused()]);
            let (client, _) = recording(Client::new(&url));
            assert!(client.land_resending(&land_request(false)).is_err());
            assert!(client.read_resending("asking", || client.refs()).is_err());
            assert_eq!(seen.lock().unwrap().len(), 2);
        }
    }

    /// The tries of one refused file: few when each cost the whole of it, by
    /// time on a slow line and by bytes on a fast one.
    #[test]
    fn what_a_refused_file_costs_is_bounded() {
        let run = |mib: u64, took: Duration, went_out: bool| {
            let mut room = RoomWait::default();
            let bytes = mib << 20;
            let mut pauses = Vec::new();
            while let Some(p) = room.next(None, Sent { bytes, took }, went_out, ADMISSION_WAIT) {
                pauses.push(p);
            }
            assert!(room.waited <= ADMISSION_WAIT + took);
            pauses
        };
        let ms = Duration::from_millis;
        // 256 MiB at 20 Mbit/s, 100 Mbit/s, 1 and 10 Gbit/s.
        for (took, tries) in [
            (107_000, 2..=3),
            (21_500, 4..=6),
            (2_150, 6..=9),
            (215, 9..=9),
        ] {
            let pauses = run(256, ms(took), true);
            assert!(tries.contains(&(pauses.len() + 1)), "{took}: {pauses:?}");
            let longest = MAX_BODY_PAUSE.mul_f64(1.5);
            assert!(pauses.iter().all(|p| *p <= longest), "{pauses:?}");
            assert!(pauses[0] >= ms(took * 2).min(MAX_BODY_PAUSE));
        }
        // Refused at the head: as often as ever, the tries' time counted.
        assert!(run(256, ms(50), false).len() > 180);
        assert!(jittered_from(&run(256, ms(900), false), ms(1000)));
        // One more try is made of a file of any size.
        assert_eq!(run(4096, ms(1000), true).len(), 1);
    }

    /// Once let in, a ref move is answered as ever: a lost race ends it, and
    /// an error after a wait does not say that nothing was done.
    #[test]
    fn a_ref_move_let_in_after_a_wait_is_answered_as_ever() {
        let moved = CasRefRequest {
            expected: None,
            new: Some(a_change().id()),
            operation: None,
            message: None,
        };
        let lost = reply("409 Conflict", "", r#"{"ok":false,"current":null}"#);
        let (url, seen) = body_stub(vec![full(), lost]);
        let (client, _) = recording(Client::new(&url));
        assert!(!client.cas_ref("work", &moved).unwrap().ok);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1, seen[1].1);

        for (status, said) in [
            ("500 Internal Server Error", r#"{"error":"broke"}"#),
            ("403 Forbidden", r#"{"error":"no"}"#),
        ] {
            let answer = reply(status, "", said);
            let hint = |answers| {
                let (url, _) = body_stub(answers);
                let (client, _) = recording(Client::new(&url));
                let e = client.cas_ref("work", &moved).unwrap_err();
                assert_eq!(e.refused(), None, "{status}");
                e.hint().map(|h| h.replace(&url, "URL"))
            };
            let after_a_wait = hint(vec![full(), answer.clone()]);
            assert_eq!(after_a_wait, hint(vec![answer]), "{status}");
            assert!(!after_a_wait.unwrap_or_default().contains("too busy"));
        }
    }

    /// A land refused for its token's share is waited for like one its ref
    /// did not admit.
    #[test]
    fn a_land_waits_for_its_tokens_share_of_the_body_budget() {
        let req = land_request(false);
        let mut answers = vec![full_for_the_token(); 5];
        answers.push(landed(req.changeset));
        let (url, seen) = body_stub(answers);
        let (client, _) = recording(Client::new(&url));
        client.land_resending(&req).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 6);
    }

    /// A database the server cannot reach (503 `unavailable` with
    /// `Retry-After`, without `Leep-Refused`): the request is sent once, is
    /// not taken as refused, and the hint says to try again soon after
    /// looking, not to report a fault. A 500 keeps its hint.
    #[test]
    fn an_unreachable_database_says_wait_and_look() {
        let body = format!(
            r#"{{"error":"{}","code":"unavailable"}}"#,
            leep_core::api::DATABASE_UNAVAILABLE
        );
        let db = || reply("503 Service Unavailable", "retry-after: 2\r\n", &body);
        for (what, ok, ask) in requests_of_a_commit() {
            let (url, seen) = body_stub(vec![db(), ok.clone()]);
            let (client, _) = recording(Client::new(&url));
            let e = ask(&client).unwrap_err();
            assert_eq!(seen.lock().unwrap().len(), 1, "{what}");
            assert_eq!((e.kind(), e.refused()), (ErrorKind::Server, None), "{what}");
            assert!(
                e.to_string().contains("cannot reach its database"),
                "{what}: {e}"
            );
            let hint = e.hint().unwrap_or_default();
            assert!(
                hint.contains("few seconds") && hint.contains("see first"),
                "{what}: {hint}"
            );
            assert!(!hint.contains("report it"), "{what}: {hint}");

            let (url, _) = body_stub(vec![reply(
                "500 Internal Server Error",
                "",
                r#"{"error":"internal server error","code":"internal"}"#,
            )]);
            let (client, _) = recording(Client::new(&url));
            let hint = ask(&client)
                .unwrap_err()
                .hint()
                .unwrap_or_default()
                .to_string();
            assert!(hint.contains("report it"), "{what}: {hint}");
        }
    }

    /// Only the server's own word that nothing was done is waited on, and
    /// not by a client that must not sleep.
    #[test]
    fn a_refusal_without_leep_refused_is_not_waited_on() {
        let bare = || {
            reply(
                "503 Service Unavailable",
                "",
                r#"{"error":"down","code":"unavailable"}"#,
            )
        };
        for (what, ok, ask) in requests_of_a_commit() {
            let (url, seen) = body_stub(vec![bare(), ok.clone()]);
            let (client, _) = recording(Client::new(&url));
            assert!(ask(&client).is_err(), "{what}");
            assert_eq!(seen.lock().unwrap().len(), 1, "{what}");

            let (url, seen) = body_stub(vec![full()]);
            let (client, _) = recording(Client::new(&url).for_an_extra());
            assert_eq!(ask(&client).unwrap_err().refused(), Some("body-budget"));
            assert_eq!(seen.lock().unwrap().len(), 1, "{what}");

            // Another limit of the token (its rate): a read is tried four
            // times, as before, and a write once. A value of the header that
            // this client does not know promises nothing on a 429.
            let unknown = full_for_the_token().replace("body-budget", "later");
            for limited in [LIMITED_NOW.to_string(), unknown] {
                let (url, seen) = body_stub(vec![limited]);
                let (client, _) = recording(Client::new(&url));
                let e = ask(&client).unwrap_err();
                assert_eq!((e.kind(), e.refused()), (ErrorKind::RateLimited, None));
                let tries = if what.starts_with("GET") {
                    MAX_ATTEMPTS
                } else {
                    1
                };
                assert_eq!(seen.lock().unwrap().len(), tries as usize, "{what}");
            }
        }
    }

    #[test]
    fn without_refusal_retries_a_shed_is_reported_at_once() {
        let (url, heads) = recording_stub(vec![shed(3), found()]);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let e = Client::new(&url)
            .with_refusal_retries(false)
            .search(&id, &search_query())
            .unwrap_err();
        assert_eq!(heads.lock().unwrap().len(), 1);
        assert_eq!(e.refused(), Some("read-class"));
        assert_eq!(e.retry_after_ms(), Some(3000));
    }

    /// [`recording_stub`], keeping each request's method and path, body,
    /// and when it arrived.
    #[allow(clippy::type_complexity)]
    fn body_stub(
        responses: Vec<String>,
    ) -> (
        String,
        Arc<std::sync::Mutex<Vec<(String, String, std::time::Instant)>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = [0u8; 4096];
                let mut got = Vec::new();
                let end = loop {
                    if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                    let n = conn.read(&mut buf).unwrap();
                    assert!(n > 0, "the request ended early");
                    got.extend_from_slice(&buf[..n]);
                };
                let head = String::from_utf8_lossy(&got[..end]).to_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map_or(0, |v| v.trim().parse().unwrap());
                while got.len() < end + len {
                    let n = conn.read(&mut buf).unwrap();
                    assert!(n > 0, "the body ended early");
                    got.extend_from_slice(&buf[..n]);
                }
                let line = head.lines().next().unwrap_or_default().to_string();
                let body = String::from_utf8_lossy(&got[end..end + len]).into_owned();
                let i = {
                    let mut r = requests.lock().unwrap();
                    r.push((line, body, std::time::Instant::now()));
                    (r.len() - 1).min(responses.len() - 1)
                };
                conn.write_all(echoing(&responses[i], &got[..end]).as_bytes())
                    .unwrap();
            }
        });
        (url, seen)
    }

    /// A context pack is a query: a shed or a rate limit is waited out and
    /// asked again with the same body, as a search is.
    #[test]
    fn a_shed_or_limited_context_request_is_sent_again() {
        let id = ChangesetId(Hash::of_blob(b"x"));
        let pack = reply(
            "200 OK",
            "",
            &format!(r#"{{"ref":"main","head":"{id}","budget_bytes":1024,"bytes":0}}"#),
        );
        let limited = reply(
            "429 Too Many Requests",
            "retry-after: 0\r\n",
            r#"{"error":"rate limited","code":"rate_limited"}"#,
        );
        let (url, seen) = body_stub(vec![shed(0), limited, pack]);
        let req = ContextRequest {
            task: "t".into(),
            ..Default::default()
        };
        let p = Client::new(&url).context(&req).unwrap();
        assert_eq!(p.head, id);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen
            .iter()
            .all(|(line, body, _)| line.starts_with("post /v1/context")
                && body.contains("\"task\":\"t\"")));
    }

    fn not_admitted(retry_after: u32) -> String {
        reply(
            "503 Service Unavailable",
            &format!("retry-after: {retry_after}\r\nleep-refused: admission\r\n"),
            r#"{"error":"land not admitted: the land queue of \"main\" holds 2 batches (--land-queue-batches 2); nothing was done, send it again in 1s","code":"unavailable"}"#,
        )
    }

    fn landed(id: ChangesetId) -> String {
        reply(
            "200 OK",
            "",
            &format!(r#"{{"status":"landed","landed":"{id}","rebased":false,"attempts":1}}"#),
        )
    }

    fn land_request(keyed: bool) -> LandRequest {
        LandRequest {
            changeset: ChangesetId(Hash::of_blob(b"x")),
            target_ref: "main".into(),
            create: Some(false),
            land_id: keyed.then(new_land_id),
        }
    }

    /// ADR 0060, section 2: a land the server did not admit is sent again
    /// after `Retry-After` plus jitter, under the same land id.
    #[test]
    fn a_land_not_admitted_is_resent_after_the_wait_under_the_same_land_id() {
        let req = land_request(true);
        let (url, seen) = body_stub(vec![
            not_admitted(1),
            not_admitted(1),
            landed(req.changeset),
        ]);
        let (client, pauses) = recording(Client::new(&url));
        let resp = client.land_resending(&req).unwrap();
        assert!(matches!(resp, LandResponse::Landed { landed, .. } if landed == req.changeset));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        for (line, body, _) in seen.iter() {
            assert!(line.starts_with("post /v1/land "), "{line}");
            let sent: LandRequest = serde_json::from_str(body).unwrap();
            assert_eq!(sent, req, "the same land, under the same id");
        }
        let pauses = pauses.lock().unwrap();
        assert_eq!(pauses.len(), 2, "one wait before each resend");
        assert!(jittered_from(&pauses, Duration::from_secs(1)), "{pauses:?}");
    }

    /// `client`'s submit of a change with one file and its land, and the
    /// changeset's id.
    fn submitted(client: &Client) -> (ChangesetId, Result<Submitted>) {
        let data = b"x\n".to_vec();
        let hash = Hash::of_blob(&data);
        let cs = Changeset {
            parents: vec![],
            author: "a".into(),
            timestamp: 1,
            message: "m".into(),
            changes: BTreeMap::from([(
                leep_core::RepoPath::new("x").unwrap(),
                leep_core::FileChange::Modify {
                    content: hash,
                    kind: leep_core::FileKind::Regular,
                    size: 2,
                },
            )]),
            extra: BTreeMap::new(),
        };
        let land = SubmitLand {
            land: LandRequest {
                changeset: cs.id(),
                ..land_request(true)
            },
            stop_on_notices: false,
        };
        let files = BTreeMap::from([(hash, data)]);
        (cs.id(), client.submit(&cs, &files, None, Some(&land)))
    }

    /// A submit this client refused to send, or could not build, is an error
    /// and no land that may have happened.
    #[test]
    fn a_submit_that_never_left_landed_nothing() {
        let mut client = Client::new("http://127.0.0.1:9");
        client.bad_extra_headers = Some("bad LEEP_EXTRA_HEADERS".into());
        let unbuilt = Client::new("http://[not-an-address");
        for (what, client) in [("extra headers", client), ("no request", unbuilt)] {
            let e = match submitted(&client).1 {
                Err(e) => e,
                Ok(s) => panic!("{what}: {s:?}"),
            };
            assert_eq!(e.delivery(), Delivery::NotSent, "{what}: {e:?}");
            assert_eq!(e.kind(), ErrorKind::User, "{what}: {e:?}");
        }
    }

    /// An answer from something in front of the server leaves the submit's
    /// land open, whatever its status. The server's own says that nothing was
    /// done, except a missing route: only an older server than the one that
    /// named the feature lacks it, and this may not be the first one asked.
    #[test]
    fn a_gateways_answer_to_a_submit_settles_nothing() {
        let version = "leep-version: 0.0.1\r\n";
        for (status, leeps) in [
            ("404 Not Found", Some(true)),
            ("405 Method Not Allowed", Some(true)),
            ("411 Length Required", Some(false)),
            ("413 Content Too Large", Some(false)),
            ("415 Unsupported Media Type", Some(false)),
            ("400 Bad Request", None),
            ("401 Unauthorized", None),
            ("403 Forbidden", None),
            ("409 Conflict", None),
            ("422 Unprocessable Content", None),
            ("429 Too Many Requests", None),
            ("502 Bad Gateway", Some(true)),
        ] {
            for (from, headers, want) in
                [("a gateway", NO_ECHO, Some(true)), ("leep", version, leeps)]
            {
                let (url, _) = body_stub(vec![reply(status, headers, r#"{"error":"no"}"#)]);
                let got = match submitted(&Client::new(&url)).1 {
                    Ok(Submitted::Separately { may_have_landed }) => Some(may_have_landed),
                    Ok(r) => panic!("{status} from {from}: {r:?}"),
                    // Final: the server's own refusal of the change.
                    Err(_) => None,
                };
                assert_eq!(got, want, "{status} from {from}");
            }
        }
    }

    /// A path refused in front of the server is left alone for longer each
    /// time, never for good, and tried as ever once the server answers.
    #[test]
    fn a_submit_refused_in_front_is_tried_again_later() {
        let version = "leep-version: 0.0.1\r\n";
        let error = r#"{"error":"no"}"#;
        let now = std::time::Instant::now;
        for (status, headers, left_alone) in [
            ("404 Not Found", NO_ECHO, true),
            ("405 Method Not Allowed", NO_ECHO, true),
            ("413 Content Too Large", NO_ECHO, false),
            ("502 Bad Gateway", NO_ECHO, false),
            ("404 Not Found", version, false),
        ] {
            let (url, _) = body_stub(vec![
                reply(status, headers, error),
                reply("403 Forbidden", version, error),
            ]);
            let client = Client::new(&url);
            let _ = submitted(&client);
            assert_eq!(
                client.clone().submit_path().holds(now()),
                left_alone,
                "{status}"
            );
            let later = now() + PathRefused::FIRST;
            assert!(!client.submit_path().holds(later), "{status}");
            // Tried again and answered by the server: nothing is left of it.
            let _ = submitted(&client);
            assert!(!client.submit_path().holds(now()), "{status}");
            assert_eq!(client.submit_path().pause, Duration::ZERO, "{status}");
        }

        let mut path = PathRefused::default();
        let mut at = now();
        let mut minutes = Vec::new();
        for _ in 0..8 {
            path.refused(at);
            // One more that was under way counts as the same refusal.
            path.refused(at + Duration::from_secs(1));
            minutes.push(path.pause.as_secs() / 60);
            assert!(path.holds(at + path.pause - Duration::from_secs(1)));
            at += path.pause;
            assert!(!path.holds(at));
        }
        assert_eq!(minutes, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    /// An answer that names another changeset than the one sent is not this
    /// submit's: nothing in it is used, and the land stays open.
    #[test]
    fn a_submit_answered_for_another_changeset_settles_nothing() {
        let other = "c".repeat(64);
        let version = "leep-version: 0.0.1\r\n";
        let land =
            format!(r#"{{"status":"landed","landed":"{other}","rebased":false,"attempts":1}}"#);
        let done = format!(r#"{{"files":1,"changeset":"{other}","land":{land}}}"#);
        let stopped = format!(r#"{{"files":1,"changeset":"{other}","stopped":true}}"#);
        let refused = format!(
            r#"{{"error":"no","code":"forbidden","submitted":{{"files":1,"changeset":"{other}"}}}}"#
        );
        for (status, body) in [
            ("200 OK", done),
            ("200 OK", stopped),
            ("403 Forbidden", refused),
        ] {
            let (url, _) = body_stub(vec![reply(status, version, &body)]);
            match submitted(&Client::new(&url)).1 {
                Ok(Submitted::Separately { may_have_landed }) => assert!(may_have_landed, "{body}"),
                r => panic!("{body}: {r:?}"),
            }
        }
        // The same answers for the one sent are used.
        let (id, _) = submitted(&Client::new("http://127.0.0.1:9"));
        let body = format!(r#"{{"files":1,"changeset":"{id}","stopped":true}}"#);
        let (url, _) = body_stub(vec![reply("200 OK", version, &body)]);
        match submitted(&Client::new(&url)).1 {
            Ok(Submitted::Stored {
                id: got, stopped, ..
            }) => assert!(got == id && stopped),
            r => panic!("{r:?}"),
        }
    }

    /// A gateway's answer to a land leaves it lost, whatever its status and
    /// also for the first attempt: it may have passed the land on before.
    /// One that asks for a login says that it was not Leep that did.
    #[test]
    fn a_gateways_answer_leaves_the_land_lost() {
        let req = land_request(true);
        let gateway = |status: &str| reply(status, NO_ECHO, r#"{"error":"sign in"}"#);
        let (url, seen) = body_stub(vec![gateway("502 Bad Gateway"), gateway("403 Forbidden")]);
        let (client, _) = recording(Client::new(&url));
        let e = client.land_resending(&req).unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(e.delivery(), Delivery::Lost, "{e:?}");

        for (status, login) in [
            ("401 Unauthorized", true),
            ("403 Forbidden", true),
            ("404 Not Found", false),
            ("405 Method Not Allowed", false),
            ("413 Content Too Large", false),
            ("422 Unprocessable Content", false),
            ("429 Too Many Requests", false),
        ] {
            let (url, seen) = body_stub(vec![gateway(status)]);
            let e = Client::with_token(&url, Some("t"))
                .land_resending(&req)
                .unwrap_err();
            assert_eq!(seen.lock().unwrap().len(), 1, "{status}: sent once");
            assert_eq!(e.delivery(), Delivery::Lost, "{status}: {e:?}");
            let text = e.to_string();
            assert!(text.contains(&status[..3]), "{status}: {text}");
            assert!(
                text.contains("something in front of the Leep server"),
                "{status}: {text}"
            );
            assert_eq!(e.kind() == ErrorKind::Auth, login, "{status}: {e:?}");
        }
        let (url, _) = body_stub(vec![reply(
            "403 Forbidden",
            "leep-version: 0.0.1\r\n",
            r#"{"error":"no"}"#,
        )]);
        let e = Client::new(&url).land_resending(&req).unwrap_err();
        assert_eq!(e.delivery(), Delivery::Leep, "{e:?}");

        // A gateway that echoes the request id, after an attempt that timed
        // out: its JSON reads as Leep's in messages, but proves nothing of
        // the land, which stays lost.
        let echoing_gateway = reply("403 Forbidden", "", r#"{"error":"sign in"}"#);
        let (url, seen) = body_stub(vec![gateway("504 Gateway Timeout"), echoing_gateway]);
        let (client, _) = recording(Client::new(&url));
        let e = client.land_resending(&req).unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(e.delivery(), Delivery::Lost, "{e:?}");
    }

    /// An answer without a `Leep-` header that echoes the request id and
    /// names Leep's own reason is an older server's refusal, not a
    /// gateway's: on its own nothing landed. After an attempt that may have
    /// reached the server it says nothing of that one, and the land is lost.
    #[test]
    fn an_older_servers_refusal_is_final_only_on_a_first_try() {
        let req = land_request(true);
        let refusal = || {
            reply(
                "422 Unprocessable Entity",
                "",
                r#"{"error":"changeset c needs review: path a needs approval"}"#,
            )
        };
        let (url, seen) = body_stub(vec![refusal()]);
        let e = Client::new(&url).land_resending(&req).unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(e.delivery(), Delivery::Foreign, "{e:?}");
        assert!(!e.to_string().contains("in front of"), "{e}");

        let lost = reply("502 Bad Gateway", NO_ECHO, "");
        let (url, seen) = body_stub(vec![lost, refusal()]);
        let (client, _) = recording(Client::new(&url));
        let e = client.land_resending(&req).unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(e.delivery(), Delivery::Lost, "{e:?}");
    }

    /// Leep's own refusals before it looks at the land id (over a rate, no
    /// valid token, outside its scopes, not admitted) say nothing of an
    /// attempt before them: after one that may have reached the server the
    /// land stays lost, and never reads as "nothing landed". On their own
    /// they are final.
    #[test]
    fn leeps_refusal_after_a_lost_attempt_leaves_the_land_lost() {
        let req = land_request(true);
        let lost = reply("502 Bad Gateway", NO_ECHO, "");
        let version = "leep-version: 0.0.1\r\n";
        let refused = format!("{version}retry-after: 4\r\nleep-refused: admission\r\n");
        for (status, head) in [
            ("429 Too Many Requests", version),
            ("401 Unauthorized", version),
            ("403 Forbidden", version),
            ("503 Service Unavailable", refused.as_str()),
        ] {
            let no = reply(status, head, r#"{"error":"no"}"#);
            let (url, seen) = body_stub(vec![lost.clone(), no.clone()]);
            let (client, _) = recording(Client::new(&url));
            let client = client.with_refusal_retries(false);
            let e = client.land_resending(&req).unwrap_err();
            assert_eq!(seen.lock().unwrap().len(), 2, "{status}");
            assert_eq!(e.delivery(), Delivery::Lost, "{status}: {e:?}");

            // The lost attempt was another request, a submit.
            let (url, _) = body_stub(vec![no.clone()]);
            let client = Client::new(&url).with_refusal_retries(false);
            let e = client.land_resending_after(&req, true).unwrap_err();
            assert_eq!(e.delivery(), Delivery::Lost, "{status}: {e:?}");

            let (url, _) = body_stub(vec![no]);
            let client = Client::new(&url).with_refusal_retries(false);
            let e = client.land_resending(&req).unwrap_err();
            assert_eq!(e.delivery(), Delivery::Leep, "{status}: {e:?}");
        }

        // Refused until the wait is used up: the same.
        let (url, _) = body_stub(vec![lost, not_admitted(1)]);
        let (client, _) = recording(Client::new(&url));
        let e = client.land_resending(&req).unwrap_err();
        assert_eq!(e.delivery(), Delivery::Lost, "{e:?}");
        let hint = e.hint().unwrap_or_default();
        assert!(!hint.contains("nothing landed"), "{hint}");
    }

    /// The header says nothing was queued, so even a land without an id is
    /// resent after it; never after a 503 without it.
    #[test]
    fn an_unkeyed_land_is_resent_only_after_a_refusal_with_leep_refused() {
        let req = land_request(false);
        let (url, seen) = body_stub(vec![not_admitted(0), landed(req.changeset)]);
        Client::new(&url).land_resending(&req).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);

        let bare = reply(
            "503 Service Unavailable",
            "retry-after: 0\r\n",
            r#"{"error":"proxy says no"}"#,
        );
        let (url, seen) = body_stub(vec![bare, landed(req.changeset)]);
        let e = Client::new(&url).land_resending(&req).unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 1, "a bare 503 promises nothing");
        assert_eq!(e.kind(), ErrorKind::Server);
        assert_eq!(e.refused(), None);
    }

    /// A 409 that lost the swap is resent under the same id whether the
    /// server says `retry: true` or, being older, says nothing; after a
    /// lost answer too, the land id makes the repeat the first land's
    /// answer, so there is exactly one land either way. Only an explicit
    /// `retry: false` is final: sent once, and not retryable.
    #[test]
    fn a_409_is_resent_unless_the_server_says_retry_false() {
        let req = land_request(true);
        let lost_answer = reply("502 Bad Gateway", NO_ECHO, "");
        for field in [r#","retry":true"#, ""] {
            let lost = reply(
                "409 Conflict",
                "",
                &format!(r#"{{"error":"conflict: lost","code":"cas_lost"{field}}}"#),
            );
            let (url, seen) = body_stub(vec![lost_answer.clone(), lost, landed(req.changeset)]);
            let (client, _) = recording(Client::new(&url));
            let resp = client.land_resending(&req).unwrap();
            assert!(
                matches!(resp, LandResponse::Landed { landed, .. } if landed == req.changeset),
                "{field:?}"
            );
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 3, "{field:?}");
            for (_, body, _) in seen.iter() {
                let sent: LandRequest = serde_json::from_str(body).unwrap();
                assert_eq!(sent, req, "every resend carries the same land id");
            }
        }

        let stale = reply(
            "409 Conflict",
            "",
            r#"{"error":"conflict: the merge base moved","code":"cas_lost","retry":false}"#,
        );
        let (url, seen) = body_stub(vec![stale, landed(req.changeset)]);
        let (client, pauses) = recording(Client::new(&url));
        let e = client.land_resending(&req).unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 1, "retry: false is final");
        assert!(pauses.lock().unwrap().is_empty());
        assert_eq!(e.kind(), ErrorKind::Conflict);
        assert!(!e.is_retryable(), "{e:?}");
        assert_eq!(e.to_json()["error"]["retryable"], false);
    }

    /// A refused land is resent until one more wait would pass
    /// [`ADMISSION_WAIT`]: the budget is time, not a count. The pauses are
    /// recorded rather than slept, so this checks the real budget, at once,
    /// however slow the machine.
    #[test]
    fn refused_lands_have_a_budget_of_their_own() {
        let req = land_request(true);
        let (url, seen) = body_stub(vec![not_admitted(1)]);
        let (client, pauses) = recording(Client::new(&url));
        let e = client.land_resending(&req).unwrap_err();
        let pauses = pauses.lock().unwrap().clone();
        let sent = seen.lock().unwrap().len();
        assert_eq!(sent, pauses.len() + 1, "the first send, then one per wait");
        assert!(jittered_from(&pauses, Duration::from_secs(1)), "{pauses:?}");
        let waited: Duration = pauses.iter().sum();
        assert!(waited <= ADMISSION_WAIT, "{waited:?}");
        // It stopped because the next wait, at most 1.5 s, would pass it.
        assert!(
            waited + Duration::from_millis(1500) > ADMISSION_WAIT,
            "{waited:?}"
        );
        // So a full queue answering `Retry-After: 1` is tried for minutes,
        // far more than the five resends a count allowed.
        assert!(sent >= 200, "{sent} sends");
        let said = format!("for {:.1}s", waited.as_secs_f64());
        assert!(e.hint().unwrap().contains(&said), "{said}: {e:?}");
        assert_eq!(e.refused(), Some("admission"));
        assert_eq!(e.server_code(), Some("unavailable"));
        assert!(e.is_retryable());
        assert!(e.hint().unwrap().contains("nothing landed"), "{e:?}");

        // A wait past the budget is reported at once.
        let (url, seen) = body_stub(vec![not_admitted(301), landed(req.changeset)]);
        let (client, pauses) = recording(Client::new(&url));
        let e = client.land_resending(&req).unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(pauses.lock().unwrap().len(), 0);
        assert_eq!(e.retry_after_ms(), Some(301_000));

        // `Retry-After: 0` is waited at least ADMISSION_MIN_PAUSE, so the
        // budget still ends: no busy loop of resends.
        let (url, seen) = body_stub(vec![not_admitted(0)]);
        let (mut client, pauses) = recording(Client::new(&url));
        client.admission_wait = Duration::from_secs(1);
        client.land_resending(&req).unwrap_err();
        let pauses = pauses.lock().unwrap();
        assert!(
            pauses.iter().all(|p| *p >= ADMISSION_MIN_PAUSE),
            "{pauses:?}"
        );
        assert!(pauses.iter().sum::<Duration>() <= Duration::from_secs(1));
        assert_eq!(seen.lock().unwrap().len(), pauses.len() + 1);
    }

    /// A server with a long queue may give a land its longest turn and then
    /// refuse it once more (ADR 0156). That is no reason to give up.
    #[test]
    fn a_land_waits_more_than_one_long_turn() {
        let req = land_request(true);
        let mut answers = vec![not_admitted(30); 3];
        answers.push(landed(req.changeset));
        let (url, seen) = body_stub(answers);
        let (client, pauses) = recording(Client::new(&url));
        client.land_resending(&req).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 4);
        assert!(pauses.lock().unwrap().iter().sum::<Duration>() >= Duration::from_secs(90));
    }

    /// A refusal with `Retry-After: 0` is waited ADMISSION_MIN_PAUSE plus
    /// jitter, like any other wait: never less, and not the same for every
    /// client, or all the clients refused at once come back at once.
    #[test]
    fn a_retry_after_of_zero_is_jittered_above_the_floor() {
        let req = land_request(true);
        let (url, _) = body_stub(vec![not_admitted(0)]);
        let (mut client, pauses) = recording(Client::new(&url));
        client.admission_wait = Duration::from_secs(5);
        client.land_resending(&req).unwrap_err();
        let pauses = pauses.lock().unwrap();
        assert!(pauses.len() >= 30, "{pauses:?}");
        assert!(jittered_from(&pauses, ADMISSION_MIN_PAUSE), "{pauses:?}");
        let distinct: std::collections::BTreeSet<_> = pauses.iter().collect();
        assert!(
            distinct.len() > pauses.len() / 2,
            "the waits vary: {pauses:?}"
        );
    }

    /// The MCP server's client never sleeps: the refusal comes back at
    /// once, with its wait.
    #[test]
    fn without_refusal_retries_a_refused_land_is_reported_at_once() {
        let req = land_request(true);
        let (url, seen) = body_stub(vec![not_admitted(4), landed(req.changeset)]);
        let e = Client::new(&url)
            .with_refusal_retries(false)
            .land_resending(&req)
            .unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(e.refused(), Some("admission"));
        assert_eq!(e.retry_after_ms(), Some(4000));
    }

    /// Only the land route is resent after a refusal: another POST, and a
    /// land sent with [`Client::land`], are sent once.
    #[test]
    fn other_posts_refused_with_leep_refused_are_not_resent() {
        let (url, seen) = body_stub(vec![not_admitted(0), landed(land_request(false).changeset)]);
        let e = Client::new(&url)
            .rebase(&RebaseRequest {
                changeset: ChangesetId(Hash::of_blob(b"x")),
                onto: ChangesetId(Hash::of_blob(b"y")),
            })
            .unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(e.refused(), Some("admission"));

        let (url, seen) = body_stub(vec![not_admitted(0), landed(land_request(false).changeset)]);
        Client::new(&url).land(&land_request(true)).unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    const GATE: &str = "X-Test-Gate: gate-secret";

    /// Neither the token nor the extra headers go where a redirect points,
    /// whatever kind of request it answers.
    #[test]
    fn a_redirect_to_another_address_is_not_followed() {
        for status in ["302 Found", "307 Temporary Redirect"] {
            let (other, reached) = recording_stub(vec![reply("200 OK", "", "{}")]);
            let to = format!("location: {other}/login?code=one-time\r\n");
            let (url, asked) = recording_stub(vec![reply(status, &to, "")]);
            let c = Client::with_headers(&url, Some("leep-secret"), Some(GATE));
            let rebase = RebaseRequest {
                changeset: ChangesetId(Hash::of_blob(b"x")),
                onto: ChangesetId(Hash::of_blob(b"y")),
            };
            for e in [c.whoami().unwrap_err(), c.rebase(&rebase).unwrap_err()] {
                assert_eq!(e.kind(), ErrorKind::User, "{e}");
                let text = e.to_string();
                assert!(text.contains(&format!("{other}/login")), "{text}");
                assert!(!text.contains("one-time"), "{text}");
                let hint = e.hint().unwrap_or_default();
                assert!(hint.contains("LEEP_EXTRA_HEADERS"), "{hint}");
            }
            assert_eq!(*reached.lock().unwrap(), Vec::<String>::new());
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 2);
            assert!(asked.iter().all(|r| r.contains("gate-secret")));
        }
    }

    /// Every hop is checked, not only the first.
    #[test]
    fn a_redirect_that_leaves_on_a_later_hop_is_not_followed() {
        let (other, reached) = recording_stub(vec![reply("200 OK", "", "{}")]);
        let (url, asked) = recording_stub(vec![
            reply("307 Temporary Redirect", "location: /moved\r\n", ""),
            reply(
                "307 Temporary Redirect",
                &format!("location: {other}/login\r\n"),
                "",
            ),
        ]);
        let c = Client::with_headers(&url, Some("leep-secret"), Some(GATE));
        let e = c.whoami().unwrap_err().to_string();
        assert!(e.contains(&format!("{other}/login")), "{e}");
        assert_eq!(asked.lock().unwrap().len(), 2);
        assert_eq!(*reached.lock().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_redirect_at_the_same_address_is_followed_with_the_headers() {
        let me = r#"{"name":"me","role":"write","lineage":["me"]}"#;
        let (url, asked) = recording_stub(vec![
            reply("307 Temporary Redirect", "location: /moved\r\n", ""),
            reply("200 OK", "", me),
        ]);
        let c = Client::with_headers(&url, Some("leep-secret"), Some(GATE));
        c.whoami().unwrap();
        let asked = asked.lock().unwrap();
        assert!(asked[1].starts_with("get /moved"), "{}", asked[1]);
        assert!(asked[1].contains("gate-secret") && asked[1].contains("leep-secret"));
    }

    /// A gateway that sends http to https on its own host is still followed:
    /// the proxy is asked to connect there.
    #[test]
    fn an_upgrade_to_https_is_followed() {
        let (proxy, asked) = recording_stub(vec![
            reply(
                "308 Permanent Redirect",
                "location: https://leep.test/v1/whoami\r\n",
                "",
            ),
            reply("403 Forbidden", "", ""),
        ]);
        let mut c = Client::new("http://leep.test");
        c.http = http_builder()
            .proxy(reqwest::Proxy::all(&proxy).unwrap())
            .build()
            .unwrap();
        c.whoami().unwrap_err();
        let asked = asked.lock().unwrap();
        assert!(asked[0].starts_with("get http://leep.test/"), "{asked:?}");
        assert!(asked[1].starts_with("connect leep.test:443"), "{asked:?}");
    }

    /// The server's text in an error cannot drive the terminal or start a
    /// line that reads as leep's own: control characters are escaped, and
    /// a page of several lines (a proxy's) is indented after its first.
    /// Ordinary text in any language is unchanged.
    #[test]
    fn server_error_text_is_made_safe_where_it_arrives() {
        let answer = |status: &str, kind: &str, body: &str| {
            format!(
                "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let json = serde_json::to_string(&ErrorResponse::new(
            "bad ref \u{1b}[31mmain\u{1b}[0m\rleep: done \u{202e}é 名前 🙂",
        ))
        .unwrap();
        let auth = serde_json::to_string(&ErrorResponse::new("no\nleep: logged in")).unwrap();
        // A page that is not Leep's is never shown, and plain text that is
        // not Leep's is one escaped line, cut; Leep's own text never is.
        let page: String = (1..=40).map(|i| format!("<p>{i}</p>\n")).collect();
        let lines: String = (1..=40).map(|i| format!("{i}\n")).collect();
        let long = serde_json::to_string(&ErrorResponse::new(lines.trim_end())).unwrap();
        let plain = format!("upstream\nconnect error\u{7} {}", "x".repeat(400));
        let leep_plain = |status: &str, body: &str| {
            format!(
                "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\nleep-version: 0.0.1\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let (url, _) = recording_stub(vec![
            answer("400 Bad Request", "application/json", &json),
            answer(
                "409 Conflict",
                "text/html",
                "<html>\r\n<b>busy</b>\nleep: ok\u{7}\n",
            ),
            answer("403 Forbidden", "application/json", &auth),
            answer("409 Conflict", "text/html", &page),
            answer("409 Conflict", "application/json", &long),
            // A gateway's own text, which echoes no request id.
            answer("502 Bad Gateway", "text/plain\r\nx-stub-no-echo: 1", &plain),
            leep_plain("413 Payload Too Large", "length limit exceeded\n"),
            answer("530 <unknown status code>", "text/html", &page),
        ]);
        let c = Client::new(&url);
        let e = c.get_ref("main").unwrap_err();
        assert_eq!(
            e.message(),
            "server: bad ref \\u{1b}[31mmain\\u{1b}[0m\\rleep: done \\u{202e}é 名前 🙂 \
             (400 Bad Request)"
        );
        let e = c.get_ref("main").unwrap_err();
        assert_eq!(
            e.message(),
            "HTTP 409 Conflict from something in front of the Leep server, not from Leep"
        );
        let e = c.get_ref("main").unwrap_err();
        assert!(
            e.message().contains("no\n  leep: logged in"),
            "{}",
            e.message()
        );
        assert!(!e.message().contains("\nleep"), "{}", e.message());
        let e = c.get_ref("main").unwrap_err();
        assert!(!e.message().contains('<'), "{}", e.message());
        let e = c.get_ref("main").unwrap_err();
        assert!(e.message().contains("\n  40 (409"), "{}", e.message());
        let e = c.get_ref("main").unwrap_err();
        let m = e.message();
        assert!(
            m.starts_with(
                "HTTP 502 Bad Gateway from something in front of the Leep server, not from \
                 Leep: upstream connect error\\u{7} xxx"
            ) && m.ends_with("x...")
                && !m.contains('\n'),
            "{m}"
        );
        assert_eq!(e.hint(), Some("the answer did not come from leep-server, which may be stopped or restarting; run the command again later"));
        let e = c.get_ref("main").unwrap_err();
        assert_eq!(
            e.message(),
            "server: length limit exceeded (413 Payload Too Large)"
        );
        let e = c.get_ref("main").unwrap_err();
        assert_eq!(
            e.message(),
            "HTTP 530 from something in front of the Leep server, not from Leep"
        );
    }

    /// A client for `https://leep.test` whose HTTPS goes through a proxy
    /// stub answering every CONNECT with `status`.
    fn proxied_client(status: &str) -> Client {
        let (proxy, _) = recording_stub(vec![format!(
            "HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )]);
        let mut c = Client::new("https://leep.test");
        c.http = Http::builder()
            .proxy(reqwest::Proxy::https(&proxy).unwrap())
            .build()
            .unwrap();
        c
    }

    #[test]
    fn a_proxy_refusing_connect_is_a_user_error_not_unreachable() {
        for (status, said) in [
            ("403 Forbidden", "refused to connect to leep.test"),
            (
                "407 Proxy Authentication Required",
                "asked for proxy authentication (407)",
            ),
        ] {
            let e = proxied_client(status).server_features().unwrap_err();
            assert_eq!(e.kind(), ErrorKind::User, "{status}: {e}");
            assert_eq!(e.exit_code(), 1);
            assert!(!e.is_retryable());
            assert_eq!(e.delivery(), Delivery::NotSent, "{status}: {e:?}");
            let text = e.to_string();
            assert!(text.contains(said) && text.contains("leep.test"), "{text}");
            let hint = e.hint().unwrap_or_default();
            assert!(hint.contains("allow"), "{hint}");
            assert!(!hint.contains("leep-server runs"), "{hint}");
        }
    }

    /// What servers older than features answer stays "no features"; what a
    /// gateway answers in the server's place is an error.
    #[test]
    fn only_a_ready_document_or_an_old_servers_404_names_features() {
        let answer = |status: &str, kind: &str, body: &str| {
            format!(
                "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let not_found = serde_json::to_string(&ErrorResponse::new("no such endpoint")).unwrap();
        let old = [
            // From before features: the ready document without the field,
            // which leaves out an empty `failed` too.
            answer("200 OK", "application/json", r#"{"status":"ready"}"#),
            answer(
                "200 OK",
                "application/json\r\nx-stub-no-echo: 1",
                r#"{"status":"ready","failed":[]}"#,
            ),
            answer(
                "503 Service Unavailable",
                "application/json",
                r#"{"status":"not ready","failed":[{"store":"meta","error":"x"}]}"#,
            ),
            // A 404 that echoes the request id is Leep's own.
            answer("404 Not Found", "application/json", &not_found),
        ];
        for a in old {
            let (url, _) = recording_stub(vec![a.clone()]);
            let f = Client::new(&url).server_features();
            assert_eq!(f.unwrap(), Vec::<String>::new(), "{a}");
        }
        let (url, _) = recording_stub(vec![answer(
            "503 Service Unavailable",
            "application/json",
            r#"{"status":"not ready","failed":[],"features":["land-id"]}"#,
        )]);
        assert_eq!(
            Client::new(&url).server_features().unwrap(),
            vec!["land-id"]
        );

        let page = "<!DOCTYPE html><html><body>Error</body></html>";
        for (status, kind, exit) in [
            ("503 Service Unavailable", ErrorKind::Server, 3),
            ("502 Bad Gateway", ErrorKind::Server, 3),
            ("530 <none>", ErrorKind::Server, 3),
            ("200 OK", ErrorKind::Server, 3),
        ] {
            let (url, _) = recording_stub(vec![answer(status, "text/html", page)]);
            let e = Client::new(&url).server_features().unwrap_err();
            assert_eq!(e.kind(), kind, "{status}: {e}");
            assert_eq!(e.exit_code(), exit, "{status}: {e}");
            assert!(!e.message().contains('<'), "{status}: {e}");
            assert!(e.message().contains("not from Leep"), "{status}: {e}");
        }
        let (url, _) = recording_stub(vec![answer("200 OK", "text/html", page)]);
        let e = Client::new(&url).server_features().unwrap_err();
        assert!(e.message().contains("GET /v1/ready"), "{e}");
        assert!(!e.is_retryable());
        assert!(e.hint().unwrap_or_default().contains("LEEP_EXTRA_HEADERS"));
        let (url, _) = recording_stub(vec![answer("404 Not Found", "text/html", page)]);
        assert!(Client::new(&url).server_features().is_err());

        // What cannot be told from a gateway's answer names no features: a
        // bare 404 (a server from before `/v1/ready`, or a proxy that does
        // not route it), and JSON that is not the ready document.
        let foreign = "text/plain\r\nx-stub-no-echo: 1";
        let json = "application/json\r\nx-stub-no-echo: 1";
        for (status, kind, body) in [
            ("404 Not Found", foreign, ""),
            ("404 Not Found", json, not_found.as_str()),
            ("200 OK", "application/json", r#"{"status":"ok"}"#),
            ("200 OK", json, r#"{"status":"ready","upstream":"a"}"#),
            (
                "503 Service Unavailable",
                json,
                r#"{"error":"no healthy upstream"}"#,
            ),
            ("502 Bad Gateway", json, r#"{"status":"ready"}"#),
        ] {
            let (url, _) = recording_stub(vec![answer(status, kind, body)]);
            let e = Client::new(&url).server_features().unwrap_err();
            assert!(
                !e.is_retryable() || status.starts_with('5'),
                "{status} {body}: {e}"
            );
        }
    }

    /// An answer without leep-server's headers is one line and named as
    /// coming from in front of the server; only a 5xx says the server may
    /// be restarting.
    #[test]
    fn a_gateways_json_error_is_one_line_and_hints_by_status() {
        let foreign = |status: &str, body: &str| reply(status, NO_ECHO, body);
        let long = format!(r#"{{"error":"no\nhealthy upstream {}"}}"#, "y".repeat(400));
        let (url, _) = recording_stub(vec![
            foreign("502 Bad Gateway", &long),
            foreign("413 Payload Too Large", r#"{"error":"body too large"}"#),
            foreign("408 Request Timeout", r#"{"error":"slow client"}"#),
        ]);
        let c = Client::new(&url);
        let e = c.get_ref("main").unwrap_err();
        let m = e.message();
        assert!(
            m.starts_with(
                "HTTP 502 Bad Gateway from something in front of the Leep server, not from \
                 Leep: no healthy upstream yyy"
            ) && m.ends_with("y...")
                && !m.contains('\n'),
            "{m}"
        );
        assert!(e.hint().unwrap_or_default().contains("restarting"), "{e:?}");
        let e = c.get_ref("main").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::User, "{e}");
        assert!(
            !e.hint().unwrap_or_default().contains("restarting"),
            "{e:?}"
        );
        let e = c.get_ref("main").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Timeout, "{e}");
        assert!(
            !e.hint().unwrap_or_default().contains("restarting"),
            "{e:?}"
        );
    }

    #[test]
    fn a_refused_connection_stays_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let e = Client::new(&url).server_features().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Unreachable, "{e}");
        assert!(e.hint().unwrap_or_default().contains("leep-server"));
    }

    #[test]
    fn a_503_without_leep_refused_is_not_retried() {
        let bare = reply(
            "503 Service Unavailable",
            "retry-after: 0\r\n",
            r#"{"error":"proxy says no"}"#,
        );
        let (url, heads) = recording_stub(vec![bare, found()]);
        let id = ChangesetId(Hash::of_blob(b"x"));
        let e = Client::new(&url).search(&id, &search_query()).unwrap_err();
        assert_eq!(heads.lock().unwrap().len(), 1);
        assert_eq!(e.kind(), ErrorKind::Server);
        assert_eq!(e.refused(), None);
        assert_eq!(e.retry_after_ms(), None);
    }

    /// Leep's answer while its database cannot be reached.
    fn away_answer(after: u32) -> String {
        reply(
            "503 Service Unavailable",
            &format!("leep-version: 0.0.0\r\nretry-after: {after}\r\n"),
            r#"{"error":"the database is unavailable","code":"unavailable"}"#,
        )
    }

    /// A read the server is away for waits the stated time and goes once
    /// more; a write, a second such answer, a pause over the limit and a
    /// client that must not sleep get the error at once.
    #[test]
    fn a_read_the_server_is_away_for_is_sent_once_more() {
        let id = ChangesetId(Hash::of_blob(b"x"));
        let (url, heads) = recording_stub(vec![away_answer(0), found()]);
        Client::new(&url).search(&id, &search_query()).unwrap();
        assert_eq!(heads.lock().unwrap().len(), 2);

        let (url, heads) = recording_stub(vec![away_answer(0), away_answer(0), found()]);
        let e = Client::new(&url).search(&id, &search_query()).unwrap_err();
        assert_eq!(heads.lock().unwrap().len(), 2);
        assert_eq!(e.kind(), ErrorKind::Server);
        assert_eq!(e.refused(), None);

        let over = MAX_RETRY_WAIT.as_secs() as u32 + 1;
        let (url, heads) = recording_stub(vec![away_answer(over), found()]);
        Client::new(&url).search(&id, &search_query()).unwrap_err();
        assert_eq!(heads.lock().unwrap().len(), 1);

        let (url, heads) = recording_stub(vec![away_answer(0), found()]);
        Client::new(&url)
            .for_an_extra()
            .search(&id, &search_query())
            .unwrap_err();
        assert_eq!(heads.lock().unwrap().len(), 1);

        for (what, ok, ask) in requests_of_a_commit() {
            let (url, seen) = body_stub(vec![away_answer(0), ok]);
            let (client, _) = recording(Client::new(&url));
            let tries = if what.starts_with("GET") { 2 } else { 1 };
            assert_eq!(ask(&client).is_ok(), tries == 2, "{what}");
            assert_eq!(seen.lock().unwrap().len(), tries, "{what}");
        }
    }

    /// [`Client::until`] cuts off an ordinary request too, not only a
    /// download: a land's report must not wait on a server that is stuck.
    /// With nothing left of it, the request is not sent at all.
    #[test]
    fn a_time_limit_cuts_off_a_request_that_gets_no_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let seen = conns.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in listener.incoming() {
                seen.fetch_add(1, Ordering::SeqCst);
                held.push(conn);
            }
        });
        let id = ChangesetId(Hash::of_blob(b"x"));
        let past = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        let e = Client::new(&url)
            .until(past)
            .get_changeset(&id)
            .unwrap_err();
        assert!(
            past.elapsed() < Duration::from_secs(2),
            "{:?}",
            past.elapsed()
        );
        assert_eq!(
            (e.kind(), e.delivery()),
            (ErrorKind::Timeout, Delivery::NotSent)
        );
        assert_eq!(e.unsure(), None);
        assert_eq!(conns.load(Ordering::SeqCst), 0);

        let started = std::time::Instant::now();
        let c = Client::new(&url).until(started + Duration::from_millis(300));
        c.get_changeset(&id).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }

    /// One answer of `head` (its header lines) and `body`; the request's
    /// head comes back on the channel.
    fn serve_bytes(
        status: &'static str,
        head: String,
        body: Vec<u8>,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut got = Vec::new();
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = conn.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            let _ = tx.send(String::from_utf8_lossy(&got).to_lowercase());
            let _ = conn.write_all(
                format!(
                    "HTTP/1.1 {status}\r\n{head}content-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            );
            let _ = conn.write_all(&body);
        });
        (url, rx)
    }

    /// `start`, `n` spaces and `]`, packed as `coding` names, without the
    /// whole of it in memory.
    fn packed_spaces(coding: &str, start: &str, n: usize) -> Vec<u8> {
        let fill = |w: &mut dyn Write, n: usize| {
            let chunk = vec![b' '; 1 << 20];
            w.write_all(start.as_bytes()).unwrap();
            for _ in 0..n / chunk.len() {
                w.write_all(&chunk).unwrap();
            }
            w.write_all(b"]").unwrap();
        };
        if coding == "zstd" {
            let mut w = zstd::Encoder::new(Vec::new(), 1).unwrap();
            fill(&mut w, n);
            w.finish().unwrap()
        } else {
            let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            fill(&mut w, n);
            w.finish().unwrap()
        }
    }

    /// A client asks for both codings (ADR 0149), and an answer that
    /// unpacks to far more than its limit is refused at the limit, read as
    /// it comes: a small packed answer cannot fill memory.
    #[test]
    fn a_packed_answer_counts_its_unpacked_bytes() {
        for coding in ["zstd", "gzip"] {
            let body = packed_spaces(coding, "[", 256 << 20);
            assert!(body.len() * 100 < 256 << 20, "{coding}: {}", body.len());
            let (url, rx) = serve_bytes(
                "200 OK",
                format!("content-type: application/json\r\ncontent-encoding: {coding}\r\n"),
                body,
            );
            let c = Client::new(&url);
            let resp = c.send(c.http.get(c.url("/v1/refs"))).unwrap();
            let asked = rx.recv().unwrap();
            assert!(asked.contains("accept-encoding:"), "{asked}");
            assert!(asked.contains("gzip") && asked.contains("zstd"), "{asked}");
            let e = read_json_within::<serde_json::Value>(resp, 1 << 20).unwrap_err();
            assert!(
                e.to_string().contains("larger than 1048576 bytes unpacked"),
                "{coding}: {e}"
            );
        }
    }

    /// Within the limit, a packed answer and a plain one (a server older
    /// than ADR 0149) read the same through the client's own calls.
    #[test]
    fn packed_and_plain_answers_read_the_same() {
        let json = br#"{"name":"main","target":null}"#.to_vec();
        let z = zstd::bulk::compress(&json, 1).unwrap();
        let mut g = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        g.write_all(&json).unwrap();
        let g = g.finish().unwrap();
        for (coding, body) in [("zstd", z), ("gzip", g), ("", json.clone())] {
            let enc = if coding.is_empty() {
                String::new()
            } else {
                format!("content-encoding: {coding}\r\n")
            };
            let (url, _rx) = serve_bytes(
                "200 OK",
                format!("content-type: application/json\r\n{enc}"),
                body,
            );
            let r = Client::new(&url).get_ref("main").unwrap();
            assert_eq!(r.name, "main", "{coding}");
            assert!(r.target.is_none(), "{coding}");
        }
    }

    /// An error answer is read up to a small limit of unpacked bytes, and
    /// what came is kept: a packed page from a proxy that unpacks to far
    /// more is still known for what it is by its start (ADR 0149).
    #[test]
    fn a_packed_error_page_is_read_to_a_small_limit() {
        for coding in ["zstd", "gzip"] {
            let body = packed_spaces(coding, "<html><body>Bad gateway", 256 << 20);
            let (url, _rx) = serve_bytes(
                "502 Bad Gateway",
                format!("content-encoding: {coding}\r\n"),
                body.clone(),
            );
            let c = Client::new(&url);
            let resp = c.send_once(c.http.get(c.url("/v1/ready"))).unwrap();
            let text = read_text(resp);
            assert_eq!(text.len() as u64, MAX_TEXT_ANSWER, "{coding}");
            assert!(text.starts_with("<html><body>Bad gateway"), "{coding}");
            let (url, _rx) = serve_bytes(
                "502 Bad Gateway",
                format!("content-encoding: {coding}\r\n"),
                body,
            );
            let e = Client::new(&url).server_features().unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Server, "{coding}: {e}");
            assert!(e.message().contains("not from Leep"), "{coding}: {e}");
        }
    }
}
