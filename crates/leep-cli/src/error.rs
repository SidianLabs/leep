//! CLI error type. Every error has a kind, and the kind alone decides the
//! process exit code and the stable `code` of `--json` errors (ADR 0034).

use leep_core::outln;
use std::fmt;

/// Documented process exit codes (ADR 0034). Commands that finish but report
/// an outcome (a land conflict, an unapproved review) return these too.
pub mod exit {
    pub const OK: i32 = 0;
    /// Generic failure: bad input, a refused operation, an authentication
    /// problem. Also "no" from the predicate commands (`search` without a
    /// match, `review status` when not approved and not on the ref).
    pub const USER: i32 = 1;
    /// The command line itself is wrong (clap).
    pub const USAGE: i32 = 2;
    /// The server or the network failed; running the command again may work.
    pub const SERVER: i32 = 3;
    pub const NOT_FOUND: i32 = 4;
    /// Content conflicts to resolve, or a concurrent update that won.
    pub const CONFLICT: i32 = 5;
    /// The requested change is already the state (`commit`, `amend` and
    /// `stash push` with nothing to record).
    pub const NOTHING_TO_DO: i32 = 6;
    /// A `--wait` ran out of time before what it waited for came: nothing
    /// yet, not an error (`review status --wait`, `review request --wait`,
    /// `review inbox --wait`). Waiting again later may succeed.
    pub const NOTHING_YET: i32 = 7;
    /// Killed by SIGINT: shells report 128 + 2. Leep installs no handler.
    pub const INTERRUPTED: i32 = 130;
    /// stdout's reader went away (`leep log | head -1`): shells report
    /// 128 + 13 for SIGPIPE.
    pub const BROKEN_PIPE: i32 = leep_core::stdout::BROKEN_PIPE_EXIT;
}

/// What went wrong, as far as a caller deciding what to do next cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Bad input or a refused operation; also the 4xx answers not listed below.
    User,
    /// 401 or 403: missing, unknown or read-only token.
    Auth,
    /// A short changeset id matches more than one changeset.
    Ambiguous,
    /// The command line does not parse.
    Usage,
    /// The server could not be reached at all.
    Unreachable,
    /// A 5xx answer, a response that does not decode, or bad data from the
    /// server.
    Server,
    /// 408: the request may or may not have taken effect.
    Timeout,
    /// 429 after the client's own retries.
    RateLimited,
    NotFound,
    Conflict,
    NothingToDo,
    /// 503 from a query whose index is too far behind, after the client's
    /// own retries (ADR 0058).
    Indexing,
    /// `LEEP_SERVER` is not this working copy's server, and the command
    /// would write (ADR 0136); nothing was sent.
    ServerMismatch,
}

impl ErrorKind {
    /// The stable `code` string of a `--json` error.
    pub fn code(self) -> &'static str {
        match self {
            ErrorKind::User => "user",
            ErrorKind::Auth => "auth",
            ErrorKind::Ambiguous => "ambiguous",
            ErrorKind::Usage => "usage",
            ErrorKind::Unreachable => "unreachable",
            ErrorKind::Server => "server",
            ErrorKind::Timeout => "timeout",
            ErrorKind::RateLimited => "rate_limited",
            ErrorKind::NotFound => "not_found",
            ErrorKind::Conflict => "conflict",
            ErrorKind::NothingToDo => "nothing_to_do",
            ErrorKind::Indexing => "indexing",
            ErrorKind::ServerMismatch => "server_mismatch",
        }
    }

    pub fn exit_code(self) -> i32 {
        match self {
            ErrorKind::User
            | ErrorKind::Auth
            | ErrorKind::Ambiguous
            | ErrorKind::ServerMismatch => exit::USER,
            ErrorKind::Usage => exit::USAGE,
            ErrorKind::Unreachable
            | ErrorKind::Server
            | ErrorKind::Timeout
            | ErrorKind::RateLimited
            | ErrorKind::Indexing => exit::SERVER,
            ErrorKind::NotFound => exit::NOT_FOUND,
            ErrorKind::Conflict => exit::CONFLICT,
            ErrorKind::NothingToDo => exit::NOTHING_TO_DO,
        }
    }

    fn retryable_by_default(self) -> bool {
        matches!(
            self,
            ErrorKind::Unreachable
                | ErrorKind::Server
                | ErrorKind::Timeout
                | ErrorKind::RateLimited
                | ErrorKind::Indexing
        )
    }
}

#[derive(Debug)]
pub struct CliError {
    kind: ErrorKind,
    message: String,
    hint: Option<String>,
    retryable: bool,
    /// Full ids an ambiguous short id matched.
    candidates: Vec<String>,
    /// When the server said to retry (an indexing 503).
    retry_after_ms: Option<u64>,
    /// What the server said about a failed request; boxed so `Result`s
    /// stay small.
    origin: Option<Box<Origin>>,
    /// For an expected refusal (a land that needs review): what a person
    /// reads on stderr instead of `message`, with no HTTP status or request
    /// id. `--json` keeps the full `message` and `request_id`. A thin box
    /// (8 bytes, not a `Box<str>`'s 16) leaves room for `discarded` within
    /// the size clippy allows an error.
    #[allow(clippy::box_collection)]
    guidance: Option<Box<String>>,
    /// A command that writes files stopped and could not put all of them
    /// back as they were (some kept the user's later edits, or failed), so
    /// a caller must not say the working copy is unchanged.
    left_partly: bool,
    /// An io error that said the disk (or the quota) is full, which
    /// [`CliError::writing`] names a file and a place for.
    disk_full: bool,
    /// An io error that said the file grew past a size limit (EFBIG).
    too_large: bool,
    /// Set by [`CliError::writing`]: the error is a failed write, named.
    write_failed: bool,
    /// Set by [`CliError::writing`] for a write to the cache.
    cache_write: bool,
    /// Paths whose uncommitted content a command threw away before it
    /// failed, sorted: named with the error, since nothing else holds them.
    /// With them, the copy the run kept first. Boxed, as `origin` is, so
    /// `Result`s stay small.
    discarded: Option<Box<Discards>>,
    /// Whether the request may have reached the server, for a write whose
    /// outcome then is unknown. Not part of `--json`.
    delivery: Delivery,
}

/// What a failed command threw away, and the copy it kept of it.
#[derive(Debug, Default)]
struct Discards {
    /// Sorted, without repeats.
    paths: Vec<String>,
    /// The copy this run kept (ADR 0146): its `saved` field and line.
    saved: Option<(serde_json::Value, String)>,
}

/// Where a write that failed was going.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteTo {
    Cache,
    WorkingCopy,
    /// A file of leep's own: its records in `.leep`, its config, a login.
    Own,
}

/// Whether `e` says the disk, or the user's quota on it, is full.
pub fn disk_full(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    )
}

/// The way out of a full disk, whatever was being written.
const DISK_FULL_HINT: &str = "the disk is full. Free some space (`leep cache prune --all` \
     empties leep's cache, which may be on the same disk), then run the same command again";

/// The way out of a write past a file size limit: the shell's (`ulimit
/// -f`) or the file system's largest file.
const TOO_LARGE_HINT: &str = "the file grew past a size limit: the shell's (`ulimit -f` shows \
     it) or the largest file this file system takes. Raise the limit or free the room, then \
     run the same command again";

/// The way out of a full disk while files went to the cache or the
/// working copy, which a command that downloads files writes both.
const FILES_FULL_HINT: &str = "the disk is full. A command that downloads files needs room \
     for each file twice when the cache and the working copy are on one disk: once in the \
     cache, once in the working copy. Free some space, empty the cache with `leep cache prune \
     --all`, or set LEEP_CACHE_DIR to a cache on another disk; then run the same command \
     again, which keeps what it already downloaded unless the cache was emptied";

/// Why a failed write may or may not have been carried out
/// ([`CliError::unsure`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsure {
    /// The answer was lost or cut, or something in front of the server
    /// answered that it failed (a gateway's 5xx).
    Lost,
    /// leep-server answered that it failed (a 5xx without `Leep-Refused`).
    ServerError,
    /// The request ran out of time (a 408), its own or a gateway's: the
    /// work may have been done before it was stopped.
    TimedOut,
}

/// What a failed request says about whether the server got it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Delivery {
    /// Nothing is known: no answer came (a timeout, a dropped connection),
    /// or the error was not a request's.
    #[default]
    Unknown,
    /// No connection was made, or this client refused or could not build the
    /// request: it was never sent.
    NotSent,
    /// An answer came but could not be read whole (cut inside its body, or
    /// not what was asked for): the server may have done the work.
    Unreadable,
    /// leep-server's own answer, which says what came of the request: one
    /// with a `Leep-` header (an echoed request id is not enough, as some
    /// gateways echo it).
    Leep,
    /// Any other answer: from something in front of the server (a
    /// gateway's page or JSON), or from a server too old to send `Leep-`
    /// headers. It is not taken to say whether the server got the request.
    Foreign,
    /// An earlier attempt of the same request may have reached the server,
    /// and nothing since said what came of it.
    Lost,
}

/// The server-side names of a failed request.
#[derive(Debug, Default)]
struct Origin {
    /// The server's `code` for the error (`leep_core::api::error_code`);
    /// none from older servers.
    server_code: Option<String>,
    /// The `X-Request-Id` of the request that failed: the server's echo, or
    /// what the client sent. Names the server's log line for it.
    request_id: Option<String>,
    /// What a `land_id_reused` refusal's land id had recorded.
    land: Option<Box<leep_core::api::LandRefusal>>,
    /// The `Leep-Refused` value of a `503` the server answered before doing
    /// any work (ADR 0060), such as `read-class`.
    refused: Option<String>,
    /// The HTTP status of the answer.
    status: Option<u16>,
    /// What a failed `POST /v1/submit` stored before it failed (ADR 0150).
    submitted: Option<Box<leep_core::api::SubmitStored>>,
    /// The kinds of credentials held back from this server
    /// ([`crate::credentials`]), for `--json`.
    held_back: Vec<String>,
    /// The blob whose download failed, and the file it is the content of.
    blob: Option<FailedBlob>,
    /// Whether the answer was leep-server's own, not a gateway's.
    from_leep: bool,
    /// The branch changesets a squash's review refusal found unapproved
    /// (`branch_unapproved` in `--json`).
    branch_unapproved: Option<serde_json::Value>,
}

/// A blob that could not be downloaded, named for `--json` and, once a
/// caller that knows the files names one, by the first file with that
/// content and how many more share it.
#[derive(Debug)]
struct FailedBlob {
    hash: leep_core::Hash,
    path: Option<(String, usize)>,
}

pub type Result<T, E = CliError> = std::result::Result<T, E>;

/// `r` with `paths` named as discarded on its error: for a step after the
/// writes (saving the state or config), whose failure would otherwise hide
/// what the writes threw away.
pub fn naming_discarded<T>(r: Result<T>, paths: &[String]) -> Result<T> {
    r.map_err(|e| e.with_discarded(paths.to_vec()))
}

impl CliError {
    pub fn new(kind: ErrorKind, msg: impl Into<String>) -> Self {
        CliError {
            kind,
            message: msg.into(),
            hint: None,
            retryable: kind.retryable_by_default(),
            candidates: Vec::new(),
            retry_after_ms: None,
            origin: None,
            guidance: None,
            left_partly: false,
            disk_full: false,
            too_large: false,
            write_failed: false,
            cache_write: false,
            discarded: None,
            delivery: Delivery::Unknown,
        }
    }

    /// Show `text` to a person instead of the message and the request id:
    /// the refusal is a normal step of a workflow, not a failure to report.
    pub fn with_guidance(mut self, text: impl Into<String>) -> Self {
        self.guidance = Some(Box::new(text.into()));
        self
    }

    pub fn guidance(&self) -> Option<&str> {
        self.guidance.as_deref().map(String::as_str)
    }

    fn origin_mut(&mut self) -> &mut Origin {
        self.origin.get_or_insert_with(Box::default)
    }

    pub fn with_request_id(mut self, id: Option<String>) -> Self {
        self.origin_mut().request_id = id;
        self
    }

    pub fn request_id(&self) -> Option<&str> {
        self.origin.as_ref()?.request_id.as_deref()
    }

    pub fn with_server_code(mut self, code: Option<String>) -> Self {
        self.origin_mut().server_code = code;
        self
    }

    pub fn server_code(&self) -> Option<&str> {
        self.origin.as_ref()?.server_code.as_deref()
    }

    pub fn with_http_status(mut self, status: u16) -> Self {
        self.origin_mut().status = Some(status);
        self
    }

    /// The HTTP status of the answer that failed, when there was one.
    pub fn http_status(&self) -> Option<u16> {
        self.origin.as_ref()?.status
    }

    pub fn with_land_refusal(mut self, land: Option<Box<leep_core::api::LandRefusal>>) -> Self {
        if let Some(land) = land {
            self.origin_mut().land = Some(land);
        }
        self
    }

    /// For a land refused because its land id was already recorded for
    /// another changeset (`land_id_reused`): what that id recorded. None
    /// from servers older than the field; the message still says it.
    pub fn land_refusal(&self) -> Option<&leep_core::api::LandRefusal> {
        self.origin.as_ref()?.land.as_deref()
    }

    pub fn with_submitted(mut self, s: Option<Box<leep_core::api::SubmitStored>>) -> Self {
        if let Some(s) = s {
            self.origin_mut().submitted = Some(s);
        }
        self
    }

    /// For a submit that failed part way (ADR 0150): what it stored.
    pub fn submitted(&self) -> Option<&leep_core::api::SubmitStored> {
        self.origin.as_ref()?.submitted.as_deref()
    }

    pub fn with_refused(mut self, refused: Option<String>) -> Self {
        if refused.is_some() {
            self.origin_mut().refused = refused;
        }
        self
    }

    /// For a `503` or `429` the server refused before doing any work: the
    /// limit it names in `Leep-Refused` (ADR 0060). Sending the request again is
    /// safe; the error's `retry_after_ms` says when.
    pub fn refused(&self) -> Option<&str> {
        self.origin.as_ref()?.refused.as_deref()
    }

    /// Whether the server refused for the reason `code` names. A server that
    /// sends codes is asked by code; an older one by the stable `marker`
    /// text its message carries for that reason.
    pub fn is_server(&self, code: &str, marker: &str) -> bool {
        match self.server_code() {
            Some(c) => c == code,
            None => self.message.contains(marker),
        }
    }

    /// When the server asked to be asked again.
    pub fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }

    pub fn retry_after_ms(&self) -> Option<u64> {
        self.retry_after_ms
    }

    pub fn user(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::User, msg)
    }

    /// A server or transport failure that running the command again may fix.
    pub fn server(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Server, msg)
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, msg)
    }

    /// Content conflicts: resolving them, not retrying, is the way on.
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, msg)
    }

    /// Someone else moved the same ref first; re-reading and retrying works.
    pub fn lost_race(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, msg).retryable(true)
    }

    pub fn nothing_to_do(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::NothingToDo, msg)
    }

    /// Name the file a failed write was writing and where it was: an io
    /// error alone ("File too large", "no space left") says nothing of
    /// either. The first naming stands. A full disk, or a file past a size
    /// limit, also gets the way out; one in the cache is marked
    /// ([`CliError::is_cache_write`]). [`CliError::with_what_changed`] adds,
    /// at the end, whether the command had changed anything.
    pub fn writing(mut self, path: &std::path::Path, to: WriteTo) -> Self {
        if self.write_failed {
            return self;
        }
        self.cache_write = to == WriteTo::Cache;
        self.write_failed = true;
        let place = match to {
            WriteTo::Cache => " in the cache",
            WriteTo::WorkingCopy => " in the working copy",
            WriteTo::Own => "",
        };
        let out = self.map_message(|m| format!("{m}, writing {}{place}", path.display()));
        match to {
            _ if out.too_large => out.with_hint(TOO_LARGE_HINT),
            _ if !out.disk_full => out,
            WriteTo::Cache | WriteTo::WorkingCopy => out.with_hint(FILES_FULL_HINT),
            WriteTo::Own => out,
        }
    }

    /// For a failed write ([`CliError::writing`]) whose message does not
    /// say it already: whether the command had changed anything lasting
    /// before it ([`crate::changes`]), where that is known.
    pub fn with_what_changed(self) -> Self {
        let said = [
            "nothing was ",
            "nothing of it was",
            "nothing changed",
            "changed none",
        ]
        .iter()
        .any(|w| self.message.contains(w));
        if !self.write_failed || said {
            return self;
        }
        match crate::changes::words() {
            Some(w) => self.map_message(|m| format!("{m}; {w}")),
            None => self,
        }
    }

    /// Whether the error says the server is not answering at all, rather
    /// than failing one request: no connection, a timeout or a stall, or
    /// a 502, 503 or 504 from it or a proxy in front of it.
    pub fn is_outage(&self) -> bool {
        match self.kind {
            ErrorKind::Unreachable | ErrorKind::Timeout => true,
            ErrorKind::Server => matches!(self.http_status(), Some(502..=504)),
            _ => false,
        }
    }

    /// Whether the error is an io error that said the disk is full.
    pub fn is_disk_full(&self) -> bool {
        self.disk_full
    }

    /// Whether writing to the cache failed, which a command that only reads
    /// can go on without.
    pub fn is_cache_write(&self) -> bool {
        self.cache_write
    }

    /// Mark a write that stopped without putting everything back.
    pub fn with_left_partly(mut self) -> Self {
        self.left_partly = true;
        self
    }

    /// Name `paths`, whose uncommitted content the command threw away before
    /// it failed, with the error (on stderr and in `--json`).
    pub fn with_discarded(mut self, paths: Vec<String>) -> Self {
        if paths.is_empty() {
            return self;
        }
        let d = self.discarded.get_or_insert_with(Box::default);
        d.paths.extend(paths);
        d.paths.sort();
        d.paths.dedup();
        self
    }

    /// Name the copy this run kept ([`crate::saved::kept_this_run`]): in
    /// `--json` as `saved`, on stderr as its line.
    pub fn with_saved(mut self, saved: Option<(serde_json::Value, String)>) -> Self {
        if let Some(saved) = saved {
            self.discarded.get_or_insert_with(Box::default).saved = Some(saved);
        }
        self
    }

    pub fn discarded(&self) -> &[String] {
        self.discarded
            .as_deref()
            .map_or(&[], |d| d.paths.as_slice())
    }

    fn saved(&self) -> Option<&(serde_json::Value, String)> {
        self.discarded.as_deref().and_then(|d| d.saved.as_ref())
    }

    /// Mark what a failed request says about whether the server got it.
    pub fn with_delivery(mut self, d: Delivery) -> Self {
        self.delivery = d;
        self
    }

    pub fn delivery(&self) -> Delivery {
        self.delivery
    }

    /// Why a failed write may have been carried out, or `None` where it
    /// certainly was not: a request never sent, a 429 or a refusal before
    /// any work (`Leep-Refused`), an answer below 500 but a 408, or an
    /// error that is not a request's. A 5xx of leep-server's may follow
    /// work done (its database's answer to a COMMIT lost, say), as may a
    /// 408 (leep-server stops a request at its time limit wherever it is),
    /// and an answer from something in front of it (a gateway's 502 or
    /// 504) may follow a write the server did. A gateway's 401, 403 or 404,
    /// or its redirect to a login page, did not pass the request on.
    pub fn unsure(&self) -> Option<Unsure> {
        let status = self.http_status();
        if status == Some(429) || self.refused().is_some() {
            return None;
        }
        match self.delivery {
            Delivery::NotSent => None,
            Delivery::Leep | Delivery::Foreign if status == Some(408) => Some(Unsure::TimedOut),
            Delivery::Leep => (status.unwrap_or(0) >= 500).then_some(Unsure::ServerError),
            Delivery::Foreign => (status.unwrap_or(0) >= 500).then_some(Unsure::Lost),
            Delivery::Unreadable | Delivery::Lost => Some(Unsure::Lost),
            // No answer came, or the error is not a request's: only a lost
            // connection or a timeout may follow a write that went out.
            Delivery::Unknown => matches!(self.kind, ErrorKind::Unreachable | ErrorKind::Timeout)
                .then_some(Unsure::Lost),
        }
    }

    /// Whether a write stopped without putting everything back.
    pub fn left_partly(&self) -> bool {
        self.left_partly
    }

    /// Name the kinds of credentials held back (`held_back` in `--json`).
    pub fn with_held_back(mut self, kinds: Vec<String>) -> Self {
        self.origin_mut().held_back = kinds;
        self
    }

    /// Say whether the failed answer was leep-server's own (it echoed the
    /// request id or sent a `Leep-` header, in a body that is not a page).
    pub fn with_leep_answer(mut self, yes: bool) -> Self {
        self.origin_mut().from_leep = yes;
        self
    }

    /// Name, for `--json`, the changesets of a squashed branch that are
    /// not approved.
    pub fn with_branch_unapproved(mut self, v: serde_json::Value) -> Self {
        self.origin_mut().branch_unapproved = Some(v);
        self
    }

    /// Whether the failed answer was leep-server's own, not a gateway's.
    pub fn from_leep(&self) -> bool {
        self.origin.as_ref().is_some_and(|o| o.from_leep)
    }

    /// Mark this as the failure to download blob `h` (`blob` in `--json`).
    pub fn with_failed_blob(mut self, h: &leep_core::Hash) -> Self {
        self.origin_mut().blob = Some(FailedBlob {
            hash: *h,
            path: None,
        });
        self
    }

    /// The blob whose download failed, if that is what this error is.
    pub fn failed_blob(&self) -> Option<leep_core::Hash> {
        Some(self.origin.as_ref()?.blob.as_ref()?.hash)
    }

    /// Name `path` as the file the failed blob is the content of, and
    /// `more` other files with the same content: in the message, made safe
    /// to print ([`crate::fmt::one_line`]), and as it is in `path` and
    /// `more_paths` in `--json`.
    pub fn with_failed_path(mut self, path: &str, more: usize) -> Self {
        let Some(b) = self.origin.as_mut().and_then(|o| o.blob.as_mut()) else {
            return self;
        };
        let also = match more {
            0 => String::new(),
            1 => " and 1 more file with the same content".to_string(),
            n => format!(" and {n} more files with the same content"),
        };
        let marker = format!("(downloading blob {})", b.hash);
        let named = format!(
            "(downloading blob {}, the content of {}{also})",
            b.hash,
            crate::fmt::one_line(path)
        );
        self.message = match self.message.contains(&marker) {
            true => self.message.replace(&marker, &named),
            false => format!("{} {named}", self.message),
        };
        b.path = Some((path.to_string(), more));
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn retryable(mut self, yes: bool) -> Self {
        self.retryable = yes;
        self
    }

    pub fn with_candidates(mut self, candidates: Vec<String>) -> Self {
        self.candidates = candidates;
        self
    }

    /// The same error with a rewritten message: kind, hint and the rest stay.
    pub fn map_message(mut self, f: impl FnOnce(String) -> String) -> Self {
        self.message = f(self.message);
        self
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    pub fn is_retryable(&self) -> bool {
        self.retryable
    }

    pub fn candidates(&self) -> &[String] {
        &self.candidates
    }

    pub fn exit_code(&self) -> i32 {
        self.kind.exit_code()
    }

    /// The `--json` form: `{"error":{"code","message","hint","retryable"}}`,
    /// plus `candidates` for an ambiguous short id, `server_code` when the
    /// server named the error, `request_id` when a request failed, `land`
    /// for a reused land id, and `refused` for a request the server refused
    /// before doing any work, `held_back`, the kinds of credentials not
    /// sent to this server, `blob`, `path` and `more_paths` for a download
    /// that failed, and `discarded`, the paths whose uncommitted
    /// content the command threw away before it failed, and `saved`, the
    /// copy it kept of them first.
    pub fn to_json(&self) -> serde_json::Value {
        let mut e = serde_json::json!({
            "code": self.kind.code(),
            "message": self.message,
            "hint": self.hint,
            "retryable": self.retryable,
        });
        if !self.candidates.is_empty() {
            e["candidates"] = serde_json::json!(self.candidates);
        }
        if let Some(ms) = self.retry_after_ms {
            e["retry_after_ms"] = serde_json::json!(ms);
        }
        if let Some(c) = self.server_code() {
            e["server_code"] = serde_json::json!(c);
        }
        if let Some(id) = self.request_id() {
            e["request_id"] = serde_json::json!(id);
        }
        if let Some(land) = self.land_refusal() {
            e["land"] = serde_json::json!(land);
        }
        if let Some(r) = self.refused() {
            e["refused"] = serde_json::json!(r);
        }
        if let Some(h) = self.origin.as_ref().filter(|o| !o.held_back.is_empty()) {
            e["held_back"] = serde_json::json!(h.held_back);
        }
        if let Some(b) = self.origin.as_ref().and_then(|o| o.blob.as_ref()) {
            e["blob"] = serde_json::json!(b.hash.to_string());
            if let Some((path, more)) = &b.path {
                e["path"] = serde_json::json!(path);
                e["more_paths"] = serde_json::json!(more);
            }
        }
        if !self.discarded().is_empty() {
            e["discarded"] = serde_json::json!(self.discarded());
        }
        if let Some(saved) = self.saved() {
            e["saved"] = saved.0.clone();
        }
        if let Some(b) = self
            .origin
            .as_ref()
            .and_then(|o| o.branch_unapproved.as_ref())
        {
            e["branch_unapproved"] = b.clone();
        }
        serde_json::json!({ "error": e })
    }

    /// [`to_json`](Self::to_json) as [`report`](Self::report) prints it:
    /// on an exit 5 answer whose command could read the working copy's
    /// state, with how many paths are in conflict there.
    fn reported_json(&self) -> serde_json::Value {
        let mut j = self.to_json();
        if let Some(n) = crate::answer::for_error().filter(|_| self.exit_code() == exit::CONFLICT) {
            j["error"]["conflicted_count"] = serde_json::json!(n);
        }
        j
    }

    /// Print `leep: message` plus any candidates and hint on stderr, and
    /// with `json` also the [`to_json`](Self::to_json) document on stdout,
    /// where agents read results (ADR 0034). The last line names the request
    /// id, for a bug report to quote. An error with guidance prints that and
    /// the hint instead.
    pub fn report(&self, json: bool) {
        if json {
            outln!("{}", self.reported_json());
        }
        if let Some(g) = &self.guidance {
            eprintln!("leep: {g}");
            for line in crate::fmt::discarded_lines(self.discarded()) {
                eprintln!("{line}");
            }
            if let Some(saved) = self.saved() {
                eprintln!("{}", saved.1);
            }
            if let Some(h) = &self.hint {
                eprintln!("hint: {h}");
            }
            return;
        }
        eprintln!("leep: {}", self.message);
        for c in &self.candidates {
            eprintln!("  {c}");
        }
        for line in crate::fmt::discarded_lines(self.discarded()) {
            eprintln!("{line}");
        }
        if let Some(saved) = self.saved() {
            eprintln!("{}", saved.1);
        }
        if let Some(h) = &self.hint {
            eprintln!("hint: {h}");
        }
        if let Some(id) = self.request_id() {
            eprintln!("request id: {id}");
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        let full = disk_full(&e);
        let too_large = e.kind() == std::io::ErrorKind::FileTooLarge;
        let mut out = CliError::user(format!("io error: {e}"));
        out.too_large = too_large;
        if full {
            out.disk_full = true;
            out = out.with_hint(DISK_FULL_HINT);
        }
        out
    }
}

impl From<leep_core::Error> for CliError {
    fn from(e: leep_core::Error) -> Self {
        let kind = match &e {
            leep_core::Error::NotFound(_) => ErrorKind::NotFound,
            leep_core::Error::Conflict(_) | leep_core::Error::Stale(_) => ErrorKind::Conflict,
            _ => ErrorKind::User,
        };
        CliError::new(kind, e.to_string())
    }
}

impl From<serde_json::Error> for CliError {
    fn from(e: serde_json::Error) -> Self {
        CliError::user(format!("json error: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 5xx, or an answer lost or from something in front, may follow a
    /// write that was done; a refusal before any work, a 4xx of the
    /// server's or a request never sent did nothing.
    #[test]
    fn a_server_error_or_a_timeout_may_follow_work_done_and_a_refusal_does_not() {
        let leep = |s| {
            CliError::server("x")
                .with_http_status(s)
                .with_delivery(Delivery::Leep)
        };
        for s in [500, 502, 503, 504] {
            assert_eq!(leep(s).unsure(), Some(Unsure::ServerError), "{s}");
        }
        let refused = |s| {
            let mut e = leep(s);
            e.origin_mut().refused = Some("admission".into());
            e
        };
        assert_eq!(refused(503).unsure(), None);
        assert_eq!(refused(429).unsure(), None);
        assert_eq!(leep(429).unsure(), None);
        assert_eq!(leep(403).unsure(), None);
        let gateway = |s| {
            CliError::server("x")
                .with_http_status(s)
                .with_delivery(Delivery::Foreign)
        };
        assert_eq!(gateway(502).unsure(), Some(Unsure::Lost));
        assert_eq!(gateway(504).unsure(), Some(Unsure::Lost));
        for s in [401, 403, 404, 302, 400] {
            assert_eq!(gateway(s).unsure(), None, "{s}");
        }
        assert_eq!(leep(408).unsure(), Some(Unsure::TimedOut));
        assert_eq!(gateway(408).unsure(), Some(Unsure::TimedOut));
        for d in [Delivery::Unreadable, Delivery::Lost] {
            assert_eq!(
                CliError::server("x").with_delivery(d).unsure(),
                Some(Unsure::Lost)
            );
        }
        let unknown = |kind| CliError::new(kind, "x").with_delivery(Delivery::Unknown);
        assert_eq!(unknown(ErrorKind::Unreachable).unsure(), Some(Unsure::Lost));
        assert_eq!(unknown(ErrorKind::Timeout).unsure(), Some(Unsure::Lost));
        assert_eq!(unknown(ErrorKind::User).unsure(), None);
        assert_eq!(
            CliError::server("x")
                .with_delivery(Delivery::NotSent)
                .unsure(),
            None
        );
    }

    /// An exit 5 error after a kept copy names both the copy and the
    /// conflicts left.
    #[test]
    fn a_conflict_after_a_kept_copy_carries_saved_and_conflicted_count() {
        let saved = serde_json::json!({ "entry": 3, "files": ["a.txt"] });
        let e = CliError::conflict("stopped")
            .with_saved(Some((saved.clone(), "kept a copy".to_string())));
        crate::answer::set_for_error(Some(2));
        let j = e.reported_json();
        crate::answer::set_for_error(None);
        assert_eq!(j["error"]["saved"], saved, "{j}");
        assert_eq!(j["error"]["conflicted_count"], 2, "{j}");
        // Not known: no count, the copy still named.
        let j = e.reported_json();
        assert!(j["error"].get("conflicted_count").is_none(), "{j}");
        assert_eq!(j["error"]["saved"], saved, "{j}");
    }

    #[test]
    fn every_kind_has_a_documented_code_and_exit() {
        let table = [
            (ErrorKind::User, "user", 1, false),
            (ErrorKind::Auth, "auth", 1, false),
            (ErrorKind::Ambiguous, "ambiguous", 1, false),
            (ErrorKind::Usage, "usage", 2, false),
            (ErrorKind::Unreachable, "unreachable", 3, true),
            (ErrorKind::Server, "server", 3, true),
            (ErrorKind::Timeout, "timeout", 3, true),
            (ErrorKind::RateLimited, "rate_limited", 3, true),
            (ErrorKind::NotFound, "not_found", 4, false),
            (ErrorKind::Conflict, "conflict", 5, false),
            (ErrorKind::NothingToDo, "nothing_to_do", 6, false),
            (ErrorKind::Indexing, "indexing", 3, true),
            (ErrorKind::ServerMismatch, "server_mismatch", 1, false),
        ];
        for (kind, code, exit, retry) in table {
            let e = CliError::new(kind, "m");
            assert_eq!(
                (kind.code(), e.exit_code(), e.is_retryable()),
                (code, exit, retry)
            );
        }
    }

    #[test]
    fn json_shape_is_stable() {
        let e = CliError::not_found("revision \"x\" not found").with_hint("try `leep log`");
        assert_eq!(
            e.to_json(),
            serde_json::json!({ "error": {
                "code": "not_found", "message": "revision \"x\" not found",
                "hint": "try `leep log`", "retryable": false,
            }})
        );
        let e = CliError::new(ErrorKind::Ambiguous, "m").with_candidates(vec!["ab".into()]);
        assert_eq!(e.to_json()["error"]["hint"], serde_json::Value::Null);
        assert_eq!(
            e.to_json()["error"]["candidates"],
            serde_json::json!(["ab"])
        );
        assert_eq!(
            CliError::lost_race("m").to_json()["error"]["retryable"],
            true
        );
        let e = CliError::new(ErrorKind::Indexing, "m").with_retry_after_ms(4000);
        assert_eq!(e.to_json()["error"]["retry_after_ms"], 4000);
        assert_eq!(e.to_json()["error"]["code"], "indexing");
        assert!(CliError::user("m").to_json()["error"]
            .get("retry_after_ms")
            .is_none());
        assert!(CliError::user("m").to_json()["error"]
            .get("server_code")
            .is_none());
        let e = CliError::user("m").with_server_code(Some("not_signed".into()));
        assert_eq!(e.to_json()["error"]["server_code"], "not_signed");
        assert!(e.to_json()["error"].get("request_id").is_none());
        let e = e.with_request_id(Some("r1".into()));
        assert_eq!(e.to_json()["error"]["request_id"], "r1");
    }

    /// The paths a forced command threw away stay named when a full disk
    /// or an outage ends it, and the other way round: each is its own field.
    #[test]
    fn discarded_paths_and_a_full_disk_or_outage_hint_keep_each_other() {
        let path = std::path::Path::new("/w/a.txt");
        let full = || CliError::from(std::io::Error::from(std::io::ErrorKind::StorageFull));
        let thrown = || vec!["b.txt".to_string(), "a.txt".to_string()];
        for e in [
            full()
                .writing(path, WriteTo::WorkingCopy)
                .with_discarded(thrown()),
            full()
                .with_discarded(thrown())
                .writing(path, WriteTo::WorkingCopy),
        ] {
            assert_eq!(e.discarded(), ["a.txt", "b.txt"]);
            assert!(e.message().ends_with("in the working copy"), "{e}");
            assert!(e.hint().unwrap().contains("leep cache prune --all"));
            let j = e.to_json();
            assert_eq!(
                j["error"]["discarded"],
                serde_json::json!(["a.txt", "b.txt"])
            );
            assert!(j["error"]["hint"]
                .as_str()
                .unwrap()
                .contains("LEEP_CACHE_DIR"));
        }
        let outage = CliError::new(ErrorKind::Timeout, "no answer")
            .with_discarded(thrown())
            .with_hint("run the same command again");
        assert_eq!(outage.discarded(), ["a.txt", "b.txt"]);
        assert_eq!(outage.hint(), Some("run the same command again"));
    }

    #[test]
    fn a_full_disk_names_the_file_the_place_and_the_way_out() {
        let path = std::path::Path::new("/c/ab/cdef");
        for kind in [
            std::io::ErrorKind::StorageFull,
            std::io::ErrorKind::QuotaExceeded,
        ] {
            let e = CliError::from(std::io::Error::from(kind)).writing(path, WriteTo::Cache);
            assert!(e.is_disk_full());
            assert!(
                e.message().ends_with(", writing /c/ab/cdef in the cache"),
                "{e}"
            );
            let hint = e.hint().unwrap();
            for part in [
                "twice",
                "leep cache prune --all",
                "LEEP_CACHE_DIR",
                "same command",
            ] {
                assert!(hint.contains(part), "{part}: {hint}");
            }
        }
        let e = CliError::from(std::io::Error::from(std::io::ErrorKind::StorageFull))
            .writing(path, WriteTo::WorkingCopy);
        assert!(e.message().ends_with("in the working copy"), "{e}");
        // Not a download: no word of one, and the file is named.
        let full = || CliError::from(std::io::Error::from(std::io::ErrorKind::StorageFull));
        for e in [full(), full().writing(path, WriteTo::Own)] {
            let hint = e.hint().unwrap();
            assert!(!hint.contains("downloads"), "{hint}");
            assert!(!hint.contains("clone"), "{hint}");
            assert!(hint.contains("leep cache prune --all"), "{hint}");
            assert!(hint.contains("same command"), "{hint}");
        }
        let e = full().writing(path, WriteTo::Own);
        assert!(e.message().ends_with(", writing /c/ab/cdef"), "{e}");
        // Any other error names the file too, without the disk's hint;
        // named once.
        let e = CliError::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .writing(path, WriteTo::Cache)
            .writing(std::path::Path::new("/other"), WriteTo::Own);
        assert!(
            e.message().ends_with(", writing /c/ab/cdef in the cache"),
            "{e}"
        );
        assert!(e.hint().is_none());
        // A file past a size limit says which limit.
        let e = CliError::from(std::io::Error::from(std::io::ErrorKind::FileTooLarge))
            .writing(path, WriteTo::WorkingCopy);
        assert!(e.message().ends_with("in the working copy"), "{e}");
        assert!(e.hint().unwrap().contains("ulimit -f"), "{e:?}");
    }

    #[test]
    fn server_reasons_go_by_code_then_by_marker() {
        let new = CliError::user("changeset x needs review")
            .with_server_code(Some("needs_review".into()));
        assert!(new.is_server("needs_review", "needs review"));
        assert!(!new.is_server("not_signed", "needs review"));
        // An older server sends no code: the marker decides.
        let old = CliError::user("changeset x needs review");
        assert!(old.is_server("needs_review", "needs review"));
        assert!(!old.is_server("not_signed", "is not signed"));
    }
}
