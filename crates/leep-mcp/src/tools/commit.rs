//! `leep_commit_and_land`: the agent write path, with no working copy.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use leep_cli::client::{new_land_id, refused_unread, Submitted};
use leep_cli::error::{CliError, Delivery, ErrorKind};
use leep_core::api::{
    error_code, Conflict, ConflictRename, FileInfo, LandRequest, LandResponse, Notice, RefLogEntry,
    SubmitLand,
};
use leep_core::changeset::{
    EXTRA_AGENT_MODEL, EXTRA_AGENT_PROMPT, EXTRA_AGENT_REQUEST_ID, EXTRA_AGENT_SESSION,
    EXTRA_AGENT_TESTS,
};
use leep_core::refname::MISSING_REF_MARKER;
use leep_core::review::NEEDS_REVIEW_MARKER;
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, LandId, RepoPath};
use serde::Deserialize;
use serde_json::{json, Value};

use super::conflicts_first::WayOn;
use super::known::{Against, Gives};
use super::resolve::conflict_request;
use super::session::notices_text;
use super::{as_text, parse_args, truncate, ToolError, ToolOutput, ToolResult, DEFAULT_REF};
use crate::Server;

/// Per-side cap for text shown in a conflict report.
const MAX_CONFLICT_TEXT: usize = 64 * 1024;

/// How long a landed call may spend, every request together, counting the
/// files its changeset changes; as `leep branch` gives its own extra.
const COUNT_WITHIN: Duration = Duration::from_secs(1);

/// Above this many files sent, a land reports the count sent instead of
/// asking the server what changed.
const COUNT_UP_TO: usize = 1000;

/// What a conflict report may return, so an agent's context does not pay
/// for every conflicting file in full.
#[derive(Clone, Copy, Debug)]
pub struct ReportLimits {
    /// Bytes the conflicts with their text take in the report, counted
    /// as serialised (escaping can make text up to six times as long).
    /// The first conflict always has its text; one that does not fit after
    /// it is still named, with its sizes, and its sides are read with
    /// `leep_read_file`.
    pub text: usize,
    /// Conflicting paths named, in a report and in the refusal of
    /// `leep_resolve_and_land` that names the paths still unresolved.
    pub named: usize,
    /// How long reading the sides may take in all: the agent waits for the
    /// conflict's id meanwhile. The sides not read by then are named without
    /// their text.
    pub reading: Duration,
    /// How much of it may go to reads that fail, retries included. Less
    /// than `reading`, so that a server in trouble is given up on soon and a
    /// distant one that answers is not.
    pub failing: Duration,
}

impl Default for ReportLimits {
    fn default() -> Self {
        ReportLimits {
            text: 128 * 1024,
            named: 1_000,
            reading: Duration::from_secs(30),
            failing: Duration::from_secs(10),
        }
    }
}

/// A conflict report's parts, bounded by [`ReportLimits`].
pub(super) struct Report {
    /// The conflicts named, each with its sides' text unless `text_left_out`.
    pub items: Vec<Value>,
    /// Hidden characters in the text returned (and only there).
    pub found: Vec<super::hidden::Found>,
    /// At most `MAX_CLEAN_LISTED` of the cleanly merged paths.
    pub clean_paths: Vec<Value>,
    pub clean_count: usize,
    /// Conflicts named without their text.
    pub left_out: usize,
    /// Conflicts past the names limit, only counted.
    pub unnamed: usize,
    /// Sides named without their text because reading them failed.
    pub unreadable: usize,
    /// Where `leep_read_file` reads each side, when some text was left out
    /// or could not be read.
    pub read_sides: Option<Value>,
}

/// Cleanly merged paths a report lists; the rest are counted. A merge of
/// the default ref brings in everyone's work.
pub(super) const MAX_CLEAN_LISTED: usize = 200;

impl Report {
    /// The report's counts of what it cut, added to `v` (none for a report
    /// that cut nothing, which stays as it was), and the guidance that
    /// says how to get the rest. `cli` is how to do it in a working copy.
    pub(super) fn limits_said(
        &self,
        v: &mut Value,
        total: usize,
        limits: ReportLimits,
        cli: &str,
    ) -> Option<String> {
        let mut said = Vec::new();
        if self.clean_count > MAX_CLEAN_LISTED {
            v["clean_count"] = json!(self.clean_count);
            said.push(format!(
                "`clean_paths` lists only the first {MAX_CLEAN_LISTED} of the {} cleanly merged \
                 paths, in path order; `clean_count` gives the total, and all of them are kept.",
                self.clean_count
            ));
        }
        if self.left_out > 0 || self.unnamed > 0 {
            v["conflict_count"] = json!(total);
        }
        if let Some(r) = &self.read_sides {
            v["read_sides"] = r.clone();
        }
        if self.unreadable > 0 {
            let which = match self.unreadable {
                1 => "1 side could not be read just now: it has".to_string(),
                n => format!("{n} sides could not be read just now: each has"),
            };
            said.push(format!(
                "The text of {which} `unreadable`, the reason, and no `text`. The conflict is \
                 kept all the same. Before you resolve such a path, read every side that has \
                 `unreadable` with leep_read_file, `path` the conflict's path and `rev` that \
                 side's revision in `read_sides` (if `base` is null, leep_merge_base of `ours` \
                 and `theirs` gives it). Do not guess what it holds."
            ));
        }
        if self.left_out > 0 {
            said.push(format!(
                "To keep this answer small, the text of {} conflicting paths was left out: each \
                 has `text_left_out` and its sides' sizes, and no merge with markers. Read a side \
                 with leep_read_file, `path` the conflict's path and `rev` that side's revision in \
                 `read_sides` (if `base` is null, leep_merge_base of `ours` and `theirs` gives \
                 it). Where such a conflict has `start_from`, the side that is null moved the \
                 file: read its new file at `start_from.path` and `start_from.rev`, and the other \
                 side's edit at `add_edit_of.path` and `add_edit_of.rev`. The hidden character \
                 notice covers only the text returned here.",
                self.left_out
            ));
        }
        if self.unnamed > 0 {
            v["conflicts_not_named"] = json!(self.unnamed);
            said.push(format!(
                "Only the first {named} of the {total} conflicting paths are named, in path \
                 order; {rest} more are counted in `conflicts_not_named`. Resolve the ones named \
                 and call leep_resolve_and_land: it refuses, naming in path order up to {named} \
                 paths that still have no resolution, with their sizes. Call it again with all \
                 your resolutions so far plus those, until it lands. A change with this many \
                 conflicts is better split into smaller changes, or merged with the CLI in a \
                 working copy: {cli}.",
                named = limits.named,
                rest = self.unnamed,
            ));
        }
        (!said.is_empty()).then(|| said.join(" "))
    }

    /// The hidden character notice for the text returned, saying that text
    /// left out was not looked at.
    pub(super) fn notice(&self) -> Option<String> {
        let n = super::hidden::notice(&self.found)?;
        Some(match self.left_out {
            0 => n,
            _ => format!(
                "{n}\n(Only the text returned was looked at; the text left out of this report \
                 (`text_left_out`) was not.)"
            ),
        })
    }
}
/// Ref log pages read, at most, to find a land id whose land this process
/// did not send, so nothing says how far back it can be.
const RECORD_SCAN_PAGES: usize = 10;
/// The same for one it sent, where the search stops at the time of the send:
/// only a very busy ref, asked long after, has more.
const SENT_SCAN_PAGES: usize = 100;
const RECORD_SCAN_PAGE: usize = 1000;
/// How far the server's clock, which dates the log, may be behind this
/// process's, in seconds. More only makes a land that is in the log read as
/// one that may still come.
const CLOCK_SLACK: i64 = 600;
/// Text of a `land_id_reused` refusal from servers that send no code.
const LAND_ID_REUSED_MARKER: &str = "; use a new land id";
/// Changesets the pre-flight check stopped, remembered per MCP process;
/// the oldest is forgotten first.
const MAX_STOPPED: usize = 64;

/// A changeset a call made and then did not land, because the pre-flight
/// check stopped it (ADR 0096 amendment).
#[derive(Clone)]
pub(crate) struct Stopped {
    id: ChangesetId,
    target_ref: String,
    /// What was created, with its timestamp zeroed: a later call making
    /// the same changes lands this changeset instead of making another.
    content: Changeset,
    /// The request it belongs to, which keeps naming its land.
    request_id: Option<String>,
    /// Whether the call that made it may create the ref.
    create: bool,
    /// The notices that stopped it, said again when a call without
    /// `force` asks to land it.
    notices: Vec<Notice>,
}

/// A land that was sent, and no answer since says whether it happened.
pub(crate) struct Unanswered {
    target_ref: String,
    create: bool,
    /// The request its land id is derived from, if any.
    request_id: Option<String>,
    /// The changesets sent to land under the id, of which at most one
    /// lands: one request can have been sent with other changes since.
    changesets: Vec<ChangesetId>,
    /// When this process first sent it, by its own clock: the ref's log
    /// has it no earlier.
    first_sent: i64,
}

/// How many of the principal's sessions are read to find this agent's
/// base: one page.
const SESSIONS_READ: usize = 200;

/// What is known of a land sent under a land id before.
pub(super) enum Earlier {
    /// None was, or it was answered.
    Answered,
    /// The ref's log has it.
    Landed(Box<RefLogEntry>),
    Unknown(Unsure),
}

/// A land of one of `sent` may have happened, or may still. `sent` is empty
/// for a request this process remembers no land of: one sent before a
/// restart may have.
pub(super) struct Unsure {
    pub(super) sent: Vec<ChangesetId>,
    /// The ref's log was read and does not have it.
    pub(super) log_read: bool,
}

/// What a ref's log says of a land id.
enum Logged {
    Found(Box<RefLogEntry>),
    /// Not in the part of the log that could have it.
    Absent,
    /// Not in the pages read, and the log goes on.
    Unread,
}

#[derive(Default)]
pub(crate) struct StoppedLands(VecDeque<Stopped>);

impl StoppedLands {
    fn find(&self, id: ChangesetId, target_ref: &str) -> Option<&Stopped> {
        self.0
            .iter()
            .find(|s| s.id == id && s.target_ref == target_ref)
    }

    /// The newest stop of `id`, on whichever ref.
    fn find_id(&self, id: ChangesetId) -> Option<&Stopped> {
        self.0.iter().rev().find(|s| s.id == id)
    }

    /// The stopped changeset a call making `cs` for `target_ref` reuses:
    /// one with the same parents, author, message, changes and metadata
    /// (`agent.request_id` among them), whatever its timestamp.
    fn reusable(&self, cs: &Changeset, target_ref: &str) -> Option<ChangesetId> {
        let content = timeless(cs);
        self.0
            .iter()
            .find(|s| s.target_ref == target_ref && s.content == content)
            .map(|s| s.id)
    }

    fn remember(&mut self, s: Stopped) {
        self.forget(s.id);
        self.0.push_back(s);
        while self.0.len() > MAX_STOPPED {
            self.0.pop_front();
        }
    }

    pub(super) fn forget(&mut self, id: ChangesetId) {
        self.0.retain(|s| s.id != id);
    }
}

/// A changeset a call made whose land the server refused for review: a
/// later call making the same changes lands it, once approved, instead of
/// making another that nobody approved. Not a pre-flight stop: that call
/// needs no `force`.
pub(crate) struct Awaiting {
    id: ChangesetId,
    target_ref: String,
    /// What a repeat of the call matches ([`refusal_key`]; for
    /// `leep_resolve_and_land`, the changeset without its timestamp).
    key: Changeset,
}

/// The changesets refused for review, remembered per MCP process; the
/// oldest is forgotten first, and one is forgotten when it lands.
#[derive(Default)]
pub(crate) struct AwaitingReview(VecDeque<Awaiting>);

impl AwaitingReview {
    /// The refused changeset a call whose key is `key` reuses on
    /// `target_ref`.
    pub(super) fn reusable(&self, key: &Changeset, target_ref: &str) -> Option<ChangesetId> {
        self.0
            .iter()
            .find(|a| a.target_ref == target_ref && a.key == *key)
            .map(|a| a.id)
    }

    /// Whether `id` was refused for review on `target_ref`, and its key.
    pub(super) fn find(&self, id: ChangesetId, target_ref: &str) -> Option<&Changeset> {
        self.0
            .iter()
            .find(|a| a.id == id && a.target_ref == target_ref)
            .map(|a| &a.key)
    }

    fn remember(&mut self, a: Awaiting) {
        self.forget(a.id);
        self.0.push_back(a);
        while self.0.len() > MAX_STOPPED {
            self.0.pop_front();
        }
    }

    pub(super) fn forget(&mut self, id: ChangesetId) {
        self.0.retain(|a| a.id != id);
    }
}

/// What identifies a `leep_commit_and_land` call to its repeat after a
/// refusal for review: `cs` without its timestamp, with the changes as the
/// caller gave them. Without `base` (`based` false) the parent is the ref's
/// head at the time of the call, which moves while a review waits, so it is
/// left out, and with it the kinds read there: the repeat lands the
/// changeset the first call made, which the server rebases onto the head,
/// where whole files made anew would write over what landed since.
fn refusal_key(cs: &Changeset, given: BTreeMap<RepoPath, FileChange>, based: bool) -> Changeset {
    Changeset {
        parents: if based {
            cs.parents.clone()
        } else {
            Vec::new()
        },
        timestamp: 0,
        changes: given,
        ..cs.clone()
    }
}

/// `cs` without its timestamp: what two calls making the same changes share.
pub(super) fn timeless(cs: &Changeset) -> Changeset {
    Changeset {
        timestamp: 0,
        ..cs.clone()
    }
}

/// Which tool stopped a land, for how to go on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lander {
    Commit,
    Resolve,
}

/// The land id of `request_id` on `target_ref` (ADR 0057), namespaced by
/// the author and, when set, the agent session. Derived, not random, so
/// every MCP process of the same agent sends the same one: a retry after a
/// restart, at any age, is answered from the server's record instead of
/// landing again, while two agents that pick the same `request_id` land
/// independently.
///
/// The NUL separators cannot be forged: `author` and `session` come from
/// environment variables, which cannot hold NUL, `refname::validate` refuses
/// control characters in `target_ref`, and `request_id` goes last.
pub fn request_land_id(
    author: &str,
    session: Option<&str>,
    target_ref: &str,
    request_id: &str,
) -> LandId {
    let mut h = blake3::Hasher::new();
    h.update(b"leep-mcp-land-id\0");
    for part in [author, session.unwrap_or(""), target_ref] {
        h.update(part.as_bytes());
        h.update(b"\0");
    }
    h.update(request_id.as_bytes());
    LandId::from_bytes(&h.finalize().as_bytes()[..LandId::MIN_LEN])
        .expect("16 bytes is a valid land id")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(default)]
    message: String,
    #[serde(default)]
    changes: Vec<Edit>,
    base: Option<String>,
    target_ref: Option<String>,
    #[serde(default)]
    create_ref: bool,
    prompt: Option<String>,
    tests: Option<String>,
    /// Land this existing changeset instead of making one: the retry of a
    /// call whose answer was lost.
    changeset: Option<String>,
    /// Land without the pre-flight check (ADR 0096 amendment).
    #[serde(default)]
    force: bool,
    /// Client-chosen id of this request. A second call with the same id
    /// lands at most once: in this process it lands the changeset the first
    /// call made, and in any process the server answers the land id derived
    /// from it with the first land's result.
    request_id: Option<String>,
}

pub(super) fn non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Edit {
    pub path: String,
    content: Option<String>,
    #[serde(default)]
    delete: bool,
    /// `None` keeps the file's existing kind (executable bit, symlink), so an
    /// agent editing a script doesn't silently strip `+x`.
    pub executable: Option<bool>,
}

impl Edit {
    /// The change this edit makes, its content added to `blobs`. Without
    /// `executable` the kind is `Regular`, for the caller to replace with the
    /// file's existing kind.
    pub(super) fn change(
        &self,
        blobs: &mut BTreeMap<Hash, Vec<u8>>,
    ) -> Result<FileChange, ToolError> {
        match (&self.content, self.delete) {
            (Some(_), true) => Err(ToolError(format!(
                "{}: give either content or delete:true, not both",
                self.path
            ))),
            (None, false) => Err(ToolError(format!(
                "{}: give content (new file text) or delete:true",
                self.path
            ))),
            (None, true) => Ok(FileChange::Delete),
            (Some(text), false) => {
                let data = text.as_bytes().to_vec();
                let hash = Hash::of_blob(&data);
                let size = data.len() as u64;
                blobs.insert(hash, data);
                let kind = match self.executable {
                    Some(true) => FileKind::Executable,
                    _ => FileKind::Regular,
                };
                Ok(FileChange::Modify {
                    content: hash,
                    kind,
                    size,
                })
            }
        }
    }
}

/// What a repository holds, for whether a ref may start without history.
enum Repository {
    Empty,
    Main(ChangesetId),
    WithoutMain,
}

/// The base the server recorded for the agent's session.
enum SessionBase {
    Found(ChangesetId),
    /// No session, or one without a base.
    None,
    /// The server could not be asked: an older server, a refusal, or no
    /// principal.
    Unreadable,
}

impl Server {
    /// Whether the repository is empty, judged as the first land on `main`
    /// judges it: no `main` and no other ref.
    fn repository(&self) -> Result<Repository, CliError> {
        if let Some(head) = self.client.get_ref(super::DEFAULT_REF)?.target {
            return Ok(Repository::Main(head));
        }
        Ok(if self.client.refs()?.refs.is_empty() {
            Repository::Empty
        } else {
            Repository::WithoutMain
        })
    }

    /// Where to read the files before committing again: `(id, what it
    /// is)`, or `None` when there is no `main` to name.
    fn head_to_name(&self, repo: &Repository) -> Option<(ChangesetId, String)> {
        let Repository::Main(head) = *repo else {
            return None;
        };
        Some(match self.session_base() {
            SessionBase::Found(b) => (b, "the base your session recorded".into()),
            SessionBase::None => (head, "the head of `main`".into()),
            SessionBase::Unreadable => (
                head,
                "the head of `main`; your session's base could not be read, so check that \
                 this is the version you read the files at"
                    .into(),
            ),
        })
    }

    /// Refuses a commit onto `target_ref`, which does not exist, without a
    /// base, unless the repository is empty. The base is never chosen here:
    /// the files may have been read at another version than any this could
    /// pick. The first land onto `main` stays free.
    fn new_ref_without_base(
        &self,
        target_ref: &str,
        create: bool,
    ) -> Result<Result<(), ToolError>, CliError> {
        if target_ref == super::DEFAULT_REF {
            return Ok(Ok(()));
        }
        let repo = self.repository()?;
        if matches!(repo, Repository::Empty) {
            return Ok(Ok(()));
        }
        let how = match self.head_to_name(&repo) {
            Some((base, which)) => format!(
                "Read the files at {base} ({which}) with leep_read_file and rev \"{base}\", then \
                 call again with base \"{base}\" and create_ref: true."
            ),
            None => "The repository has refs but no `main`: leep_refs lists them. Read the \
                     files at the one you started from, then call again with its head as base \
                     and create_ref: true."
                .to_string(),
        };
        let how = format!(
            "{how} A ref with no history can be made through MCP only in an empty repository, \
             or as the first `main` when other refs exist."
        );
        // Without create_ref the name may be a typo (ADR 0036): that comes first.
        Ok(Err(ToolError(if create {
            format!(
                "nothing was stored or landed: ref `{target_ref}` does not exist yet and no \
                 `base` was given, so this commit would start a history of its own holding only \
                 the files listed, without the rest of the repository. {how}"
            )
        } else {
            format!(
                "nothing was stored or landed: ref `{target_ref}` does not exist. Check the name \
                 with leep_refs. To create it: {how}"
            )
        })))
    }

    /// Refuses to create `target_ref` with `id`, a changeset without a
    /// parent, outside an empty repository: the ref would hold only its
    /// files. A root an earlier version stored can reach this through
    /// `changeset`, or through a call repeated after a refusal for review.
    /// `root` is whether `id` has no parent, when the caller has read it.
    /// `unsure` is an earlier land of the same call that was not answered:
    /// it may still come, so this call says only what it did itself.
    fn root_onto_new_ref(
        &self,
        id: ChangesetId,
        target_ref: &str,
        root: Option<bool>,
        unsure: Option<&Unsure>,
    ) -> Result<Result<(), ToolError>, CliError> {
        if self.client.get_ref(target_ref)?.target.is_some() {
            return Ok(Ok(()));
        }
        let root = match root {
            Some(r) => r,
            None => self.client.get_changeset(&id)?.changeset.parents.is_empty(),
        };
        if !root {
            return Ok(Ok(()));
        }
        let repo = self.repository()?;
        let free = match repo {
            Repository::Empty => true,
            Repository::WithoutMain => target_ref == super::DEFAULT_REF,
            Repository::Main(_) => false,
        };
        if free {
            return Ok(Ok(()));
        }
        let how = match self.head_to_name(&repo) {
            Some((base, which)) => format!(
                "Commit the change again with a base: read the files at {base} ({which}) with \
                 leep_read_file and rev \"{base}\", then call leep_commit_and_land with base \
                 \"{base}\", the changes and create_ref: true."
            ),
            None => "Commit the change again with a base: the repository has refs but no \
                     `main`, and leep_refs lists them; read the files at the one you started \
                     from and call leep_commit_and_land with its head as base, the changes and \
                     create_ref: true."
                .to_string(),
        };
        let done = match unsure {
            None => "this call landed nothing".to_string(),
            Some(u) => {
                let sent: Vec<String> = u.sent.iter().map(|id| id.to_string()).collect();
                let sent = match sent.is_empty() {
                    true => "an earlier land of this request".to_string(),
                    false => format!("the land of changeset {}", sent.join(" or ")),
                };
                format!(
                    "this call landed nothing, but {sent} was sent before and its answer was \
                     lost: {}",
                    if u.log_read {
                        format!(
                            "the log of {target_ref} does not show it yet, but it MAY STILL LAND"
                        )
                    } else {
                        format!(
                            "the log of {target_ref} could not be read to see whether it \
                             landed; it MAY HAVE LANDED, or may still"
                        )
                    }
                )
            }
        };
        Ok(Err(ToolError(format!(
            "{done}. Changeset {id} has no parent, so it has no history in common with this \
             repository, and landing it would create `{target_ref}` holding only its own \
             files. {how}"
        ))))
    }

    /// The base the server recorded for this agent's session.
    fn session_base(&self) -> SessionBase {
        let Some(key) = self.agent_session() else {
            return SessionBase::None;
        };
        let principal = self.principal();
        if principal.is_empty() {
            return SessionBase::Unreadable;
        }
        // Ended ones too: a land on a non-review ref ends the session, and
        // the base is still the version the agent read. Newest first.
        let q = [
            ("principal", principal),
            ("all", "true".to_string()),
            ("limit", SESSIONS_READ.to_string()),
        ];
        match self.client.sessions(&q) {
            Ok(resp) => {
                // Not among a full page: it may be on the next.
                let full = resp.next.is_some() || resp.sessions.len() >= SESSIONS_READ;
                match resp.sessions.into_iter().find(|s| s.session == key) {
                    Some(s) => s.base.map_or(SessionBase::None, SessionBase::Found),
                    None if full => SessionBase::Unreadable,
                    None => SessionBase::None,
                }
            }
            Err(_) => SessionBase::Unreadable,
        }
    }

    pub(super) fn commit_and_land(&self, args: Value) -> ToolResult {
        let a: Args = parse_args(args)?;
        let named_ref = non_empty(a.target_ref.as_deref());
        let target_ref = named_ref.unwrap_or("main").to_string();
        if let Some(rev) = non_empty(a.changeset.as_deref()) {
            if !a.changes.is_empty() {
                return Err(ToolError::new(
                    "give either changeset (to land one that exists) or changes, not both",
                ));
            }
            let id = self.resolve_rev(Some(rev))?;
            // A changeset a stopped call made lands where that call meant
            // it to, unless this call names a ref, and keeps naming its
            // request.
            let stopped = {
                let st = self.stopped.lock().unwrap();
                match named_ref {
                    Some(r) => st.find(id, r).cloned(),
                    None => st.find_id(id).cloned(),
                }
            };
            // So does one an unanswered land named, which it finishes.
            let (target_ref, create, request) = match stopped {
                Some(s) => (s.target_ref, a.create_ref || s.create, s.request_id),
                None => match (self.unanswered.lock().unwrap().values()).find(|u| {
                    u.changesets.contains(&id) && named_ref.is_none_or(|r| r == u.target_ref)
                }) {
                    Some(u) => (
                        u.target_ref.clone(),
                        a.create_ref || u.create,
                        u.request_id.clone(),
                    ),
                    None => (target_ref, a.create_ref, None),
                },
            };
            return self.land_existing(id, &target_ref, create, request.as_deref(), a.force);
        }
        let request_id = non_empty(a.request_id.as_deref()).map(str::to_string);
        if let Some(r) = &request_id {
            let known = self.requests.lock().unwrap().get(r).cloned();
            if let Some((id, onto)) = known {
                if onto != target_ref {
                    return Err(ToolError(format!(
                        "request_id `{r}` was used for changeset {id} on `{onto}`; use a new \
                         request_id for a different request"
                    )));
                }
                let told = |e| self.told_request(e, &target_ref, Some(r.as_str()));
                if a.changes.is_empty() || self.same_changes(id, &a.changes, told)? {
                    // Refused for review before: checked on the notices the
                    // server has now, as the same call without request_id is.
                    let refused = self
                        .awaiting_review
                        .lock()
                        .unwrap()
                        .find(id, &target_ref)
                        .cloned();
                    if let Some(key) = refused {
                        self.read_notices_now();
                        return self.check_and_land(
                            id,
                            &target_ref,
                            Some(&key),
                            a.force,
                            Some(r.as_str()),
                            a.create_ref,
                            key.changes.len(),
                            None,
                            WayOn::Commit,
                            None,
                        );
                    }
                    return self.land_existing(
                        id,
                        &target_ref,
                        a.create_ref,
                        Some(r.as_str()),
                        a.force,
                    );
                }
                // Other changes under a known id: the remembered changeset may
                // never have landed (its land failed), so forget it and let
                // the land id decide. If it did land, the server's record
                // refuses this call as `already_landed`.
                self.requests.lock().unwrap().remove(r);
            }
        }
        if a.message.trim().is_empty() {
            return Err(ToolError::new("message must not be empty"));
        }
        if a.changes.is_empty() {
            return Err(ToolError::new("changes must contain at least one entry"));
        }

        // Validate everything before touching the server.
        let mut inherit_kind: Vec<RepoPath> = Vec::new();
        let mut changes: BTreeMap<RepoPath, FileChange> = BTreeMap::new();
        let mut blobs: BTreeMap<Hash, Vec<u8>> = BTreeMap::new();
        for e in &a.changes {
            let path = RepoPath::new(e.path.as_str())
                .map_err(|err| ToolError(format!("bad path `{}`: {err}", e.path)))?;
            let change = e.change(&mut blobs)?;
            if e.executable.is_none() && matches!(change, FileChange::Modify { .. }) {
                inherit_kind.push(path.clone());
            }
            if changes.insert(path, change).is_some() {
                return Err(ToolError(format!("{}: listed more than once", e.path)));
            }
        }

        // What a repeat of this call after a refusal for review must match
        // (`refusal_key`): the changes as given, before kinds are inherited.
        let given = changes.clone();
        let based = a.base.as_deref().is_some_and(|b| !b.trim().is_empty());
        let told = |e| self.told_request(e, &target_ref, request_id.as_deref());
        let parent: Option<ChangesetId> = match a.base.as_deref().filter(|b| !b.trim().is_empty()) {
            Some(b) => Some(self.resolve_rev(Some(b))?),
            None => match self.client.get_ref(&target_ref).map_err(told)?.target {
                Some(head) => Some(head),
                // A root only in an empty repository: anywhere else it would
                // hold the listed files alone, without the rest of the tree.
                None => {
                    self.new_ref_without_base(&target_ref, a.create_ref)
                        .map_err(told)??;
                    None
                }
            },
        };
        // Without `base` the head is the base: each file there, for the
        // check below and the kinds kept.
        let at_files = match (based, parent) {
            (false, Some(head)) => Some(self.files_at(head, changes.keys()).map_err(told)?),
            _ => None,
        };
        for path in inherit_kind {
            let kind = match &at_files {
                Some(files) => files.get(&path).cloned().flatten().map(|f| f.kind),
                None => self.existing_kind(parent, &path).map_err(told)?,
            };
            if let Some(kind) = kind {
                if let Some(FileChange::Modify { kind: k, .. }) = changes.get_mut(&path) {
                    *k = kind;
                }
            }
        }
        let mut extra = BTreeMap::new();
        for (k, arg, default) in [
            (EXTRA_AGENT_MODEL, None, &self.cfg.agent_model),
            (EXTRA_AGENT_SESSION, None, &self.agent_session()),
            (
                EXTRA_AGENT_PROMPT,
                a.prompt.as_ref(),
                &self.cfg.agent_prompt,
            ),
            (EXTRA_AGENT_TESTS, a.tests.as_ref(), &self.cfg.agent_tests),
        ] {
            if let Some(v) = arg.or(default.as_ref()).filter(|v| !v.is_empty()) {
                extra.insert(k.to_string(), v.clone());
            }
        }
        if let Some(r) = &request_id {
            extra.insert(EXTRA_AGENT_REQUEST_ID.to_string(), r.clone());
        }
        let cs = Changeset {
            parents: parent.into_iter().collect(),
            author: self.cfg.author.clone(),
            timestamp: (self.clock)(),
            message: a.message,
            changes,
            extra,
        };
        let key = refusal_key(&cs, given, based);
        // A whole file read before the head moved would undo what changed
        // since: refused before anything is stored, force or not (`known`).
        // Not a repeat of a call that stored its changeset and did not land
        // it (stopped, or refused for review): that one lands, rebased.
        let unseen = match (&at_files, parent) {
            (Some(files), Some(head)) if !self.repeats_stored(&cs, &key, &target_ref) => {
                let unsure = self.repeats_unanswered(&cs.changes, &target_ref);
                let against = Against::Head {
                    target_ref: &target_ref,
                };
                Some(
                    self.check_unseen(head, against, &cs.changes, files, unsure)
                        .map_err(told)??,
                )
            }
            _ => None,
        };
        self.made(cs.id(), &cs.changes);
        let onecall = self.submit(
            &cs,
            &key,
            &blobs,
            &target_ref,
            a.create_ref,
            request_id.as_deref(),
            a.force,
        )?;
        let (created, made, first) = match onecall {
            OneCall::Stored { id, first } => (id, true, first),
            OneCall::Separately => {
                let stored = self
                    .upload(blobs)
                    .and_then(|()| self.create_or_reuse(&cs, &key, &target_ref, true));
                match stored {
                    Ok((id, made)) => (id, made, None),
                    Err(e) => {
                        // The changeset of a submit that got no answer may
                        // be stored, now or later: a repeat of the request
                        // lands that one, once the server has it. Never one
                        // of an earlier call, whose changes may be others.
                        let id = cs.id();
                        let sent = self.unanswered_land(id, &target_ref, request_id.as_deref());
                        if let (Some(r), Some(true)) = (&request_id, sent.map(|s| s.contains(&id)))
                        {
                            self.requests
                                .lock()
                                .unwrap()
                                .insert(r.clone(), (id, target_ref.clone()));
                        }
                        return Err(self.told(e, id, &target_ref, request_id.as_deref()));
                    }
                }
            }
        };
        if let Some(r) = &request_id {
            self.requests
                .lock()
                .unwrap()
                .insert(r.clone(), (created, target_ref.clone()));
        }
        let files = cs.changes.len();
        let out = if first.is_some() {
            self.report_land(
                created,
                &target_ref,
                a.create_ref,
                files,
                request_id.as_deref(),
                Some(&key),
                first,
                WayOn::Commit,
            )
        } else {
            self.check_and_land(
                created,
                &target_ref,
                made.then_some(&cs),
                a.force,
                request_id.as_deref(),
                a.create_ref,
                files,
                Some(&key),
                WayOn::Commit,
                Some(cs.parents.is_empty()),
            )
        };
        let unread = unseen.map(|c| c.unread).unwrap_or_default();
        out.map(|o| super::known::with_unread(o, &unread))
    }

    /// The pre-flight check, then the land. A land sent before and not
    /// answered was checked before it landed, so once the ref's log has it,
    /// no notice since then can stop it and it is reported as it is; while
    /// the log does not, it may still come. `key` is what
    /// [`land_and_report`](Self::land_and_report) takes as `made`. A land
    /// that would create the ref is first checked for a changeset without
    /// a parent ([`root_onto_new_ref`](Self::root_onto_new_ref)); `root`
    /// says whether `id` is one, when the caller has read it.
    #[allow(clippy::too_many_arguments)]
    fn check_and_land(
        &self,
        id: ChangesetId,
        target_ref: &str,
        made: Option<&Changeset>,
        force: bool,
        request_id: Option<&str>,
        create: bool,
        files: usize,
        key: Option<&Changeset>,
        way: WayOn,
        root: Option<bool>,
    ) -> ToolResult {
        let mut first = None;
        match self.earlier_land(id, target_ref, request_id) {
            Earlier::Landed(e) => {
                if let (Some(landed), true) = (e.new, e.land_changeset == Some(id)) {
                    first = Some(Ok(LandResponse::Landed {
                        landed,
                        rebased: landed != id,
                        attempts: 1,
                    }));
                }
                // Else this request landed another changeset: the land
                // below is told so, and answers with that one.
            }
            earlier @ (Earlier::Answered | Earlier::Unknown(_)) => {
                if create && root != Some(false) {
                    let unsure = match &earlier {
                        Earlier::Unknown(u) => Some(u),
                        _ => None,
                    };
                    self.root_onto_new_ref(id, target_ref, root, unsure)
                        .map_err(|e| self.told(e, id, target_ref, request_id))??;
                }
                if let Some(stop) = self.preflight(
                    id,
                    target_ref,
                    made,
                    force,
                    request_id,
                    create,
                    Lander::Commit,
                )? {
                    return Ok(stop);
                }
            }
        }
        self.report_land(id, target_ref, create, files, request_id, key, first, way)
    }

    /// The land id of an earlier land of `id` on `target_ref`, or of
    /// `request_id`, if one was sent and is not answered.
    fn unanswered_id(
        &self,
        id: ChangesetId,
        target_ref: &str,
        request_id: Option<&str>,
    ) -> Option<LandId> {
        let land_id = match request_id {
            Some(r) => self.request_land_id(target_ref, r),
            None => {
                let key = (id, target_ref.to_string());
                self.pending_lands.lock().unwrap().get(&key).cloned()?
            }
        };
        let known = self.unanswered.lock().unwrap().get(&land_id).is_some();
        known.then_some(land_id)
    }

    /// The changesets an unanswered land of [`unanswered_id`](Self::unanswered_id)
    /// was sent with.
    fn unanswered_land(
        &self,
        id: ChangesetId,
        target_ref: &str,
        request_id: Option<&str>,
    ) -> Option<Vec<ChangesetId>> {
        let land_id = self.unanswered_id(id, target_ref, request_id)?;
        let unanswered = self.unanswered.lock().unwrap();
        Some(unanswered.get(&land_id)?.changesets.clone())
    }

    /// What the ref's log says now of an unanswered land.
    pub(super) fn earlier_land(
        &self,
        id: ChangesetId,
        target_ref: &str,
        request_id: Option<&str>,
    ) -> Earlier {
        let (Some(land_id), Some(sent)) = (
            self.unanswered_id(id, target_ref, request_id),
            self.unanswered_land(id, target_ref, request_id),
        ) else {
            return Earlier::Answered;
        };
        let since = (self.unanswered.lock().unwrap().get(&land_id)).map(|u| u.first_sent);
        match self.logged_land(target_ref, &land_id, since) {
            Ok(Logged::Found(e)) => Earlier::Landed(e),
            r => Earlier::Unknown(Unsure {
                sent,
                log_read: matches!(r, Ok(Logged::Absent)),
            }),
        }
    }

    /// [`earlier_land`](Self::earlier_land), also of a land this process
    /// does not remember: one of `request_id` sent before a restart is
    /// looked up under the land id the request always has.
    fn earlier_land_or_logged(
        &self,
        id: ChangesetId,
        target_ref: &str,
        request_id: Option<&str>,
    ) -> Earlier {
        match (self.earlier_land(id, target_ref, request_id), request_id) {
            (Earlier::Answered, Some(r)) => {
                let land_id = self.request_land_id(target_ref, r);
                match self.logged_land(target_ref, &land_id, None) {
                    Ok(Logged::Found(e)) => Earlier::Landed(e),
                    // Beyond the pages read nothing hints at a land: most
                    // requests are new.
                    Ok(_) => Earlier::Answered,
                    Err(_) => Earlier::Unknown(Unsure {
                        sent: Vec::new(),
                        log_read: false,
                    }),
                }
            }
            (known, _) => known,
        }
    }

    /// Remember that a land of `id` under `land_id` was sent and may have
    /// happened, or that a later try of it was not answered either.
    fn note_unanswered(
        &self,
        land_id: &LandId,
        id: ChangesetId,
        target_ref: &str,
        create: bool,
        request_id: Option<&str>,
    ) {
        let first_sent = (self.clock)();
        let mut unanswered = self.unanswered.lock().unwrap();
        let mut u = unanswered.remove(land_id).unwrap_or_else(|| Unanswered {
            target_ref: target_ref.to_string(),
            create,
            request_id: request_id.map(str::to_string),
            changesets: Vec::new(),
            first_sent,
        });
        if !u.changesets.contains(&id) {
            u.changesets.push(id);
        }
        unanswered.insert(land_id.clone(), u);
    }

    /// Forget the random land id of `key`, unless a land sent under it is
    /// not answered.
    fn forget_land_id(&self, key: &(ChangesetId, String)) {
        if self.unanswered_id(key.0, &key.1, None).is_none() {
            self.pending_lands.lock().unwrap().remove(key);
        }
    }

    /// `e`, met before a land was sent: said as it is, or, when a land sent
    /// before is not answered, with what may have become of that one. `id`
    /// is this call's changeset.
    pub(super) fn told(
        &self,
        e: CliError,
        id: ChangesetId,
        target_ref: &str,
        request_id: Option<&str>,
    ) -> ToolError {
        match self.unanswered_land(id, target_ref, request_id) {
            Some(sent) => {
                let own = sent.contains(&id).then_some(id);
                may_have_landed_too(&e, own, target_ref, request_id)
            }
            None => e.into(),
        }
    }

    /// [`told`](Self::told), before the call has a changeset: only its
    /// `request_id` can name a land sent before, whose changes may not be
    /// this call's.
    fn told_request(&self, e: CliError, target_ref: &str, request_id: Option<&str>) -> ToolError {
        match request_id.and_then(|r| self.unanswered_request(target_ref, r)) {
            Some(_) => may_have_landed_too(&e, None, target_ref, request_id),
            None => e.into(),
        }
    }

    /// The changeset an unanswered land of `request_id` was first sent with.
    pub(super) fn unanswered_request(
        &self,
        target_ref: &str,
        request_id: &str,
    ) -> Option<ChangesetId> {
        let land_id = self.request_land_id(target_ref, request_id);
        let unanswered = self.unanswered.lock().unwrap();
        unanswered.get(&land_id)?.changesets.first().copied()
    }

    /// Store `cs` with `blobs` and land it in one request (ADR 0150), when
    /// the change is small, the server takes it, and nothing already said
    /// or stored would have this call do otherwise. The pre-flight check is
    /// the server's then, on the notices of the create, unless `force`.
    /// `review_key` is the call's [`refusal_key`]: a changeset refused for
    /// review is landed by its id, not made again.
    #[allow(clippy::too_many_arguments)]
    fn submit(
        &self,
        cs: &Changeset,
        review_key: &Changeset,
        blobs: &BTreeMap<Hash, Vec<u8>>,
        target_ref: &str,
        create: bool,
        request_id: Option<&str>,
        force: bool,
    ) -> Result<OneCall, ToolError> {
        let changed: Vec<String> = cs.changes.keys().map(|p| p.to_string()).collect();
        let stopped_already =
            !force && (self.client.pending_notices().iter()).any(|n| n.stops_land(&changed));
        let bytes = blobs.values().map(|b| b.len() as u64).sum();
        if stopped_already
            || self
                .stopped
                .lock()
                .unwrap()
                .reusable(cs, target_ref)
                .is_some()
            || self
                .awaiting_review
                .lock()
                .unwrap()
                .reusable(review_key, target_ref)
                .is_some()
            || !self.client.submits(blobs.len(), bytes)
        {
            return Ok(OneCall::Separately);
        }
        let key = (cs.id(), target_ref.to_string());
        let land_id = self.land_id_for(&key, request_id);
        let lost = || self.note_unanswered(&land_id, key.0, target_ref, create, request_id);
        let land = SubmitLand {
            land: LandRequest {
                changeset: key.0,
                target_ref: key.1.clone(),
                create: Some(create),
                land_id: Some(land_id.clone()),
            },
            stop_on_notices: !force,
        };
        match self.client.submit(cs, blobs, Some(target_ref), Some(&land)) {
            Ok(Submitted::Stored { id, stopped, land }) => {
                let first = match land.map(|r| *r) {
                    // An error that sending again could change is sent again,
                    // as for a land of its own request; a refusal to admit
                    // is told. None of them says that nothing landed, a 409
                    // included ([`undecided`]).
                    Some(Err(e)) if e.is_retryable() && e.refused().is_none() => {
                        lost();
                        None
                    }
                    Some(r) => Some(r.map(|reply| reply.answer)),
                    // Stopped: no land was sent under this id.
                    None if stopped => {
                        self.forget_land_id(&key);
                        None
                    }
                    // A land was asked for and the answer does not say what
                    // came of it: it may have landed, so the land sent next
                    // carries the same id.
                    None => {
                        lost();
                        None
                    }
                };
                Ok(OneCall::Stored { id, first })
            }
            Ok(Submitted::Separately { may_have_landed }) => {
                if may_have_landed {
                    lost();
                }
                Ok(OneCall::Separately)
            }
            Err(e) => {
                let e = self.told(e, key.0, target_ref, request_id);
                self.forget_land_id(&key);
                Err(e)
            }
        }
    }

    /// The id of the land of `key` (changeset and ref): the request's, or a
    /// random one kept until the land is answered.
    fn land_id_for(&self, key: &(ChangesetId, String), request_id: Option<&str>) -> LandId {
        match request_id {
            Some(r) => self.request_land_id(&key.1, r),
            None => {
                let mut pending = self.pending_lands.lock().unwrap();
                let id = pending.get(key).cloned().unwrap_or_else(new_land_id);
                pending.insert(key.clone(), id.clone());
                id
            }
        }
    }

    /// Whether `edits` make the same changes as the stored changeset `id`.
    /// One that is no longer stored counts as different.
    /// `told` words an error of asking for it.
    fn same_changes(
        &self,
        id: ChangesetId,
        edits: &[Edit],
        told: impl Fn(CliError) -> ToolError,
    ) -> Result<bool, ToolError> {
        let mut now = BTreeMap::new();
        let mut blobs = BTreeMap::new();
        for e in edits {
            let path = RepoPath::new(e.path.as_str())
                .map_err(|err| ToolError(format!("bad path `{}`: {err}", e.path)))?;
            now.insert(path, e.change(&mut blobs)?);
        }
        match self.client.get_changeset(&id) {
            Ok(info) => Ok(differing_paths(&info.changeset.changes, &now).is_empty()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(told(e)),
        }
    }

    /// Upload the blobs the server lacks.
    pub(super) fn upload(&self, blobs: BTreeMap<Hash, Vec<u8>>) -> Result<(), CliError> {
        let hashes: Vec<Hash> = blobs.keys().copied().collect();
        if hashes.is_empty() {
            return Ok(());
        }
        let missing: BTreeSet<Hash> = self.client.missing_blobs(hashes)?.into_iter().collect();
        for (hash, data) in blobs {
            if missing.contains(&hash) {
                self.client.put_blob(&hash, data)?;
            }
        }
        Ok(())
    }

    /// Land a changeset that already exists. Safe to repeat: one already on
    /// the ref, or landed there as a rebased copy, is reported as landed
    /// rather than added again. One the pre-flight check stopped lands only
    /// with `force`.
    fn land_existing(
        &self,
        id: ChangesetId,
        target_ref: &str,
        create: bool,
        request_id: Option<&str>,
        force: bool,
    ) -> ToolResult {
        let stored = self
            .client
            .get_changeset(&id)
            .map_err(|e| self.told(e, id, target_ref, request_id))?;
        let files = stored.changeset.changes.len();
        self.check_and_land(
            id,
            target_ref,
            None,
            force,
            request_id,
            create,
            files,
            None,
            WayOn::Named,
            Some(stored.changeset.parents.is_empty()),
        )
    }

    /// Store `cs`, or reuse the changeset an earlier call made with the
    /// same changes, message, parents and metadata for `target_ref`, so
    /// calling again never makes a second one. After a pre-flight stop
    /// (with `force` or not), without `force` that call is stopped again.
    /// After a refusal for review, the changeset is checked as a new one
    /// would be, on the notices the server has now, and lands once approved.
    /// Answers the id and whether to check it as new (made by this call, or
    /// reused after a refusal for review). `send_target` names the ref to
    /// the server (`Leep-Target-Ref`) as `leep_commit_and_land` does.
    pub(super) fn create_or_reuse(
        &self,
        cs: &Changeset,
        key: &Changeset,
        target_ref: &str,
        send_target: bool,
    ) -> Result<(ChangesetId, bool), CliError> {
        let reused = self.stopped.lock().unwrap().reusable(cs, target_ref);
        if let Some(id) = reused {
            return Ok((id, false));
        }
        let refused = self
            .awaiting_review
            .lock()
            .unwrap()
            .reusable(key, target_ref);
        if let Some(id) = refused {
            // The create's answer would have carried them.
            self.read_notices_now();
            return Ok((id, true));
        }
        let id = if send_target {
            self.client.create_changeset_for(cs, Some(target_ref))?
        } else {
            self.client.create_changeset(cs)?
        };
        Ok((id, true))
    }

    /// The pre-flight check (ADR 0096 amendment), before landing `id` on
    /// `target_ref`: a stop answer, or `None` and the land goes ahead.
    ///
    /// `made` is the changeset when this call just created it (or reuses
    /// one refused for review, with the notices read again). Its create's
    /// answer carries the notices for the session (ADR 0096), every one
    /// that stops a land of its files included and each said once, so a
    /// clean check costs no request: the call stops when one of them stops
    /// a land of the changed files ([`Notice::stops_land`]). A changeset a
    /// call stopped before lands only with `force`: without it the call is
    /// stopped again, with those notices and any the server has said since
    /// (`GET /v1/notices`). Any other existing changeset (finishing a call
    /// whose answer was lost) lands unchecked, as before. A stopped
    /// changeset is forgotten only once it lands.
    ///
    /// A land sent before and not answered may still go through, and the
    /// stop says so instead of that nothing landed; one the ref's log has is
    /// not stopped, and the land finds it. So is one of the same request that
    /// another process sent, before a restart.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn preflight(
        &self,
        id: ChangesetId,
        target_ref: &str,
        made: Option<&Changeset>,
        force: bool,
        request_id: Option<&str>,
        create: bool,
        lander: Lander,
    ) -> Result<Option<ToolOutput>, ToolError> {
        self.preflight_paths(
            id, target_ref, made, force, request_id, create, lander, None,
        )
    }

    /// [`preflight`](Self::preflight) looking only at `only` of the
    /// changeset's paths, when given: a merge's resolution is checked on
    /// what the agent wrote, not on what came in from the other ref.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn preflight_paths(
        &self,
        id: ChangesetId,
        target_ref: &str,
        made: Option<&Changeset>,
        force: bool,
        request_id: Option<&str>,
        create: bool,
        lander: Lander,
        only: Option<&BTreeSet<RepoPath>>,
    ) -> Result<Option<ToolOutput>, ToolError> {
        let earlier = self.stopped.lock().unwrap().find(id, target_ref).cloned();
        let changed = |content: &Changeset| -> Vec<String> {
            (content.changes.keys())
                .filter(|p| only.is_none_or(|o| o.contains(*p)))
                .map(|p| p.to_string())
                .collect()
        };
        // Forced past: what would have stopped it stops no later land of
        // this session.
        if force {
            let (content, mut past) = match (made, earlier) {
                (_, Some(s)) => (s.content, s.notices),
                (Some(cs), None) => (timeless(cs), Vec::new()),
                (None, None) => return Ok(None),
            };
            let changed = changed(&content);
            past.extend(
                (self.client.pending_notices().into_iter()).filter(|n| n.stops_land(&changed)),
            );
            self.forced_past(&past);
            return Ok(None);
        }
        // A changeset stopped before is stopped again until `force`, also
        // when a call reuses it after a refusal for review (`made` given):
        // its notices were said then, and none of them is fresh now.
        let (content, mut stops, again) = match (made, earlier) {
            (_, Some(s)) => {
                self.read_notices_now();
                (s.content, s.notices, true)
            }
            (Some(cs), None) => (timeless(cs), Vec::new(), false),
            (None, None) => return Ok(None),
        };
        let changed = changed(&content);
        let mut fresh: Vec<Notice> = Vec::new();
        let mut was: Vec<Notice> = Vec::new();
        for n in self.client.pending_notices() {
            if !n.stops_land(&changed) || fresh.contains(&n) || was.contains(&n) {
                continue;
            }
            if self.was_forced_past(&n) {
                was.push(n);
            } else {
                fresh.push(n);
            }
        }
        // Stopped before for notices all forced past since (on another
        // land): as if none stopped it.
        let again = again && stops.iter().any(|n| !self.was_forced_past(n));
        if fresh.is_empty() && !again {
            was.extend(stops);
            if !was.is_empty() {
                // Said in one line after the answer.
                self.client.forget_notices(|n| was.contains(n));
                self.passed_over(was);
            }
            return Ok(None);
        }
        let unsure = match self.earlier_land_or_logged(id, target_ref, request_id) {
            Earlier::Landed(_) => return Ok(None),
            Earlier::Unknown(u) => Some(u),
            Earlier::Answered => None,
        };
        // Said here, in the stop answer; the rest still end the result.
        self.client.forget_notices(|n| fresh.contains(n));
        let new = fresh.len();
        for n in fresh.into_iter().rev() {
            if !stops.contains(&n) {
                stops.insert(0, n);
            }
        }
        let files = content.changes.len();
        self.stopped.lock().unwrap().remember(Stopped {
            id,
            target_ref: target_ref.to_string(),
            content,
            request_id: request_id.map(str::to_string),
            create,
            notices: stops.clone(),
        });
        let stop = Stop {
            id,
            target_ref,
            create,
            files,
            notices: &stops,
            again: again.then_some(new),
            lander,
            unsure,
        };
        Ok(Some(stop.report()))
    }

    /// Ask the server for the notices it has now. Best effort, like every
    /// notice read: what it cannot say now is said on a later answer.
    fn read_notices_now(&self) {
        if self.client.notices_now().is_ok() {
            self.notice_poll.lock().unwrap().last = Some(std::time::Instant::now());
        }
    }

    /// Land `created` and report the outcome. A conflict forgets the
    /// changeset made for `request_id`, since the retry that resolves it
    /// carries new content, and is remembered for `leep_resolve_and_land`.
    /// `made` is the key of the call that made it ([`refusal_key`]): refused
    /// for review, the changeset is remembered for the same call to land
    /// once approved. `way` is how its conflicts get fixed, for a refusal
    /// that would also conflict.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn land_and_report(
        &self,
        created: ChangesetId,
        target_ref: &str,
        create: bool,
        files_changed: usize,
        request_id: Option<&str>,
        made: Option<&Changeset>,
        way: WayOn,
    ) -> ToolResult {
        self.report_land(
            created,
            target_ref,
            create,
            files_changed,
            request_id,
            made,
            None,
            way,
        )
    }

    /// How many files `landed` changes from its first parent (`parent`, or
    /// read when `None`; a root compares with the empty tree); `None` when
    /// that is not known within [`COUNT_WITHIN`], or `sent` is over
    /// [`COUNT_UP_TO`]. The land is done: a slow or busy server must not
    /// hold its answer up.
    fn changed_files(
        &self,
        landed: ChangesetId,
        parent: Option<Option<ChangesetId>>,
        sent: usize,
    ) -> Option<usize> {
        if sent > COUNT_UP_TO {
            return None;
        }
        let client = self
            .client
            .for_an_extra()
            .until(Instant::now() + COUNT_WITHIN);
        let parent = match parent {
            Some(p) => p,
            None => client
                .get_changeset(&landed)
                .ok()?
                .changeset
                .parents
                .first()
                .copied(),
        };
        let diff = client.diff(parent.as_ref(), &landed, None).ok()?;
        Some(diff.entries.len())
    }

    /// [`land_and_report`](Self::land_and_report), with the answer to the
    /// land if a submit already sent it.
    #[allow(clippy::too_many_arguments)]
    fn report_land(
        &self,
        created: ChangesetId,
        target_ref: &str,
        create: bool,
        files_changed: usize,
        request_id: Option<&str>,
        made: Option<&Changeset>,
        first: Option<Result<LandResponse, CliError>>,
        way: WayOn,
    ) -> ToolResult {
        let (landed_cs, resp) =
            self.land_creating(created, target_ref, create, request_id, made, first, way)?;
        match resp {
            LandResponse::Landed {
                landed,
                rebased,
                attempts,
            } => {
                // Landed (now, or before by this request): nothing stopped
                // is left to land.
                self.stopped.lock().unwrap().forget(created);
                self.awaiting_review.lock().unwrap().forget(created);
                *self.position.lock().unwrap() = Some((landed, target_ref.to_string()));
                let mut v = json!({
                    "status": "landed",
                    "landed": landed.to_string(),
                    "changeset": landed_cs.to_string(),
                    "target_ref": target_ref,
                    "rebased": rebased,
                    "attempts": attempts,
                    "files_changed": files_changed,
                });
                if landed_cs == created {
                    // A file sent as the head has it changes nothing: the
                    // count is what the landed changeset changes.
                    let parent = match (rebased, made) {
                        // The key of a call without `base` keeps no parents: read them.
                        (false, Some(m)) if !m.parents.is_empty() => {
                            Some(m.parents.first().copied())
                        }
                        _ => None,
                    };
                    let changed = self.changed_files(landed, parent, files_changed);
                    return Ok(counted(v, changed, target_ref, landed));
                }
                // The request landed before, from another call or process.
                let r = request_id.unwrap_or_default();
                self.requests
                    .lock()
                    .unwrap()
                    .insert(r.to_string(), (landed_cs, target_ref.to_string()));
                v["from_record"] = json!(true);
                // It did land, so an error met now is not one of a call that
                // did nothing.
                let not_compared = |e: CliError| {
                    ToolError(format!(
                        "request_id `{r}` had already landed changeset {landed_cs} on \
                         {target_ref} (as {landed}); it was not landed again. Whether its \
                         changes are this call's could not be checked: {}. Call again with the \
                         same request_id and changes to check.{}",
                        super::describe(&e),
                        wait_first(&e)
                    ))
                };
                let earlier = match self.client.get_changeset(&landed_cs) {
                    Ok(info) => info.changeset.changes,
                    // Reclaimed since it landed (ADR 0059): the record still
                    // stands, there is just nothing left to compare.
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        v["note"] = json!(format!(
                            "request_id `{r}` had already landed changeset {landed_cs} on \
                             {target_ref}; it was not landed again. That changeset is no longer \
                             stored, so this call's changes were not compared with it."
                        ));
                        return Ok(ToolOutput::json(v));
                    }
                    Err(e) => return Err(not_compared(e)),
                };
                let now = self.client.get_changeset(&created);
                let now = now.map_err(not_compared)?.changeset.changes;
                v["files_changed"] = json!(earlier.len());
                let differ = differing_paths(&earlier, &now);
                if differ.is_empty() {
                    v["note"] = json!(format!(
                        "request_id `{r}` had already landed changeset {landed_cs} on \
                         {target_ref}; it was not landed again."
                    ));
                    let changed = self.changed_files(landed, None, earlier.len());
                    return Ok(counted(v, changed, target_ref, landed));
                }
                v["status"] = json!("already_landed");
                v["differing_paths"] = json!(differ);
                v["note"] = json!(format!(
                    "request_id `{r}` already landed changeset {landed_cs} on {target_ref}, \
                     whose changes differ from this call's at `differing_paths`. Nothing new \
                     landed. If this is a different change, call again with a new request_id."
                ));
                let mut out = ToolOutput::json(v);
                out.is_error = true;
                Ok(out)
            }
            LandResponse::Conflicts {
                onto,
                conflicts,
                clean,
            } => {
                if let Some(r) = request_id {
                    self.requests.lock().unwrap().remove(r);
                }
                let request = request_id
                    .map(str::to_string)
                    .unwrap_or_else(|| conflict_request(&created, &onto));
                let id = self.remember_conflict(
                    target_ref, created, onto, &conflicts, &clean, &request, create,
                );
                self.conflict_report(target_ref, created, onto, &id, &conflicts, &clean)
            }
        }
    }

    /// [`request_land_id`] for this server's author and agent session.
    pub(super) fn request_land_id(&self, target_ref: &str, request_id: &str) -> LandId {
        request_land_id(
            &self.cfg.author,
            self.cfg.agent_session.as_deref().filter(|s| !s.is_empty()),
            target_ref,
            request_id,
        )
    }

    /// Whether a call making `cs` (`key`) for `target_ref` repeats one that
    /// stored its changeset and did not land it: the pre-flight check
    /// stopped it, or the server refused it for review.
    fn repeats_stored(&self, cs: &Changeset, key: &Changeset, target_ref: &str) -> bool {
        self.stopped
            .lock()
            .unwrap()
            .reusable(cs, target_ref)
            .is_some()
            || (self.awaiting_review.lock().unwrap())
                .reusable(key, target_ref)
                .is_some()
    }

    /// Whether a land of `changes` onto `target_ref` repeats one this
    /// process sent and got no answer for: it may have landed.
    fn repeats_unanswered(
        &self,
        changes: &BTreeMap<RepoPath, FileChange>,
        target_ref: &str,
    ) -> bool {
        let gives = Gives::of(changes);
        let made = self.made.lock().unwrap();
        self.unanswered.lock().unwrap().values().any(|u| {
            u.target_ref == target_ref && u.changesets.iter().any(|c| made.get(c) == Some(&gives))
        })
    }

    /// Kind of `path` at `parent`, if the file exists there.
    pub(super) fn existing_kind(
        &self,
        parent: Option<ChangesetId>,
        path: &RepoPath,
    ) -> Result<Option<FileKind>, CliError> {
        let Some(parent) = parent else {
            return Ok(None);
        };
        Ok(self
            .client
            .files(&parent, path.as_str())?
            .files
            .into_iter()
            .find(|f| &f.path == path)
            .map(|f| f.kind))
    }

    /// Land, creating the ref only when asked to or on the first land onto
    /// `main` of an empty repository, like `leep land` (ADR 0036). Its id is
    /// derived from `request_id`; without one, the land gets a random id
    /// kept until it is answered. `first` is the answer to the first
    /// attempt, if it was sent already. Answers the changeset that landed: a
    /// land id the ref already recorded for another changeset (the same
    /// request, landed by an earlier call) is answered for that one. `way`
    /// is how the caller's changeset gets its conflicts fixed when the land
    /// is refused for review and would also conflict.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn land_creating(
        &self,
        changeset: ChangesetId,
        target_ref: &str,
        create: bool,
        request_id: Option<&str>,
        made: Option<&Changeset>,
        first: Option<Result<LandResponse, CliError>>,
        way: WayOn,
    ) -> Result<(ChangesetId, LandResponse), ToolError> {
        self.land_creating_failing(changeset, target_ref, create, request_id, made, first)
            .map_err(|f| match f {
                LandFailed::Land {
                    sent,
                    error,
                    sent_before,
                } => {
                    let own = sent == changeset;
                    // Fixing a conflict makes a new changeset that a review
                    // asked for now would not cover: first the conflicts
                    // (ADR 0060, amendment of 2026-12-27).
                    let review = matches!(land_failure(&error, sent), LandFailure::Review { .. });
                    let found = review
                        .then(|| leep_cli::conflicts_first::check(&self.client, sent, target_ref));
                    // An earlier land of the same request, or a commit with
                    // more than one parent, is not the caller's to make again.
                    let way = match (&way, made) {
                        _ if !own => WayOn::Named,
                        (WayOn::Commit, Some(cs)) if cs.parents.len() != 1 => WayOn::Named,
                        _ => way,
                    };
                    super::conflicts_first::land_error(
                        land_error(*error, sent, target_ref, sent_before, request_id, own),
                        found,
                        sent,
                        target_ref,
                        way,
                        sent_before,
                    )
                }
                LandFailed::Said(e) => e,
            })
    }

    /// [`Server::land_creating`], with a failed land's error as the server
    /// gave it, for a tool that words its own way on.
    pub(super) fn land_creating_failing(
        &self,
        changeset: ChangesetId,
        target_ref: &str,
        create: bool,
        request_id: Option<&str>,
        made: Option<&Changeset>,
        first: Option<Result<LandResponse, CliError>>,
    ) -> Result<(ChangesetId, LandResponse), LandFailed> {
        let key = (changeset, target_ref.to_string());
        let land_id = self.land_id_for(&key, request_id);
        let sent_before = self
            .unanswered_land(changeset, target_ref, request_id)
            .is_some();
        // A refusal in a submit's answer says as little of the lands before
        // it as one of a land's own request.
        let mut first = first.map(|r| {
            r.map_err(|e| match sent_before && refused_unread(&e) {
                true => e.with_delivery(Delivery::Lost),
                false => e,
            })
        });
        let send = |cs: ChangesetId, create: bool, sent_before: bool| {
            let req = LandRequest {
                changeset: cs,
                target_ref: target_ref.to_string(),
                create: Some(create),
                land_id: Some(land_id.clone()),
            };
            self.client.land_resending_after(&req, sent_before)
        };
        // An error names the changeset last sent, the one a retry must land.
        let mut land = |create: bool| {
            let mut sent = changeset;
            let mut r = first
                .take()
                .unwrap_or_else(|| send(changeset, create, sent_before));
            if let Err(e) = &r {
                if let (Some(request), true) = (
                    request_id,
                    e.is_server(error_code::LAND_ID_REUSED, LAND_ID_REUSED_MARKER),
                ) {
                    match self.recorded_changeset(e, target_ref, &land_id) {
                        Ok(Some(earlier)) => {
                            sent = earlier;
                            // That one did land: a refusal now does not
                            // say that nothing was done.
                            r = send(earlier, create, true);
                        }
                        Ok(None) => {
                            r = Err(CliError::user(format!(
                                "request_id `{request}` already landed something on \
                                 `{target_ref}` (land id {land_id}), and it was not landed \
                                 again; see leep_reflog for what. Use a new request_id for a \
                                 new change."
                            )))
                        }
                        Err(e) => r = Err(e.with_delivery(Delivery::Lost)),
                    }
                }
            }
            match &r {
                Ok(_) => {
                    self.unanswered.lock().unwrap().remove(&land_id);
                }
                Err(e) if undecided(e) => {
                    self.note_unanswered(&land_id, sent, target_ref, create, request_id);
                }
                Err(_) => {}
            }
            // Only an error that sending again could change keeps the id, or
            // one that leaves an earlier attempt unanswered.
            if !r.as_ref().is_err_and(|e| e.is_retryable()) {
                self.forget_land_id(&key);
            }
            r.map(|resp| (sent, resp)).map_err(|e| (sent, Box::new(e)))
        };
        let fail = |(sent, e): (ChangesetId, Box<CliError>)| {
            if let Some(cs) = made.filter(|_| sent == changeset && needs_review(&e)) {
                self.awaiting_review.lock().unwrap().remember(Awaiting {
                    id: changeset,
                    target_ref: target_ref.to_string(),
                    key: timeless(cs),
                });
            }
            LandFailed::Land {
                sent,
                error: e,
                sent_before,
            }
        };
        match land(create) {
            Err((_, e)) if missing_ref(&e) => {
                if target_ref == DEFAULT_REF {
                    let refs = self
                        .client
                        .refs()
                        .map_err(|e| {
                            LandFailed::Said(self.told(e, changeset, target_ref, request_id))
                        })?
                        .refs;
                    if refs.is_empty() {
                        return land(true).map_err(fail);
                    }
                    // Another client's first land got there in between.
                    if refs.contains_key(DEFAULT_REF) {
                        return land(false).map_err(fail);
                    }
                }
                let landed = landed_yet(sent_before);
                Err(LandFailed::Said(ToolError(format!(
                    "ref `{target_ref}` does not exist and nothing {landed}. Check the name \
                     with leep_refs, or call again with create_ref:true to create it."
                ))))
            }
            other => other.map_err(fail),
        }
    }

    /// The changeset `target_ref` recorded for `land_id`: named by the
    /// server's refusal, or else found in the ref's log.
    fn recorded_changeset(
        &self,
        refusal: &CliError,
        target_ref: &str,
        land_id: &LandId,
    ) -> Result<Option<ChangesetId>, CliError> {
        let named = refused_changeset(refusal, land_id);
        if named.is_some() {
            return Ok(named);
        }
        Ok(match self.logged_land(target_ref, land_id, None)? {
            Logged::Found(e) => e.land_changeset,
            Logged::Absent | Logged::Unread => None,
        })
    }

    /// The move the log of `target_ref` records for `land_id`, looked for
    /// back to `since` when the land was not sent before then.
    fn logged_land(
        &self,
        target_ref: &str,
        land_id: &LandId,
        since: Option<i64>,
    ) -> Result<Logged, CliError> {
        let pages = match since {
            Some(_) => SENT_SCAN_PAGES,
            None => RECORD_SCAN_PAGES,
        };
        let oldest = since.map(|t| t.saturating_sub(CLOCK_SLACK));
        let mut after: Option<String> = None;
        for _ in 0..pages {
            let page = self.client.ref_log_page(
                Some(target_ref),
                None,
                after.as_deref(),
                RECORD_SCAN_PAGE,
            )?;
            let past = (page.entries.last()).is_some_and(|e| oldest.is_some_and(|t| e.time < t));
            if let Some(e) = page
                .entries
                .into_iter()
                .find(|e| e.land_id.as_ref() == Some(land_id))
            {
                return Ok(Logged::Found(Box::new(e)));
            }
            match page.next {
                Some(n) if !past => after = Some(n),
                _ => return Ok(Logged::Absent),
            }
        }
        Ok(Logged::Unread)
    }

    /// The parts of a conflict report every tool shares: each conflict's
    /// sides as text (capped), with where to start a moved file from (the
    /// revisions of the `ours` and `theirs` sides), the hidden text found in
    /// them, and the paths that merged cleanly. Bounded by the server's
    /// [`ReportLimits`]: a conflict whose text does not fit the budget is
    /// named with its sizes and `text_left_out`, and past the names limit
    /// the first ones in path order are named and the rest counted. A small
    /// report is as it was before the limits. A side that cannot be read, or
    /// not in the time the limits give, is named with the reason instead: the
    /// conflict is remembered by now, and failing or waiting here would keep
    /// its id from the agent.
    pub(super) fn conflict_items(
        &self,
        conflicts: &[Conflict],
        clean: &BTreeMap<RepoPath, FileChange>,
        ours_at: ChangesetId,
        theirs_at: ChangesetId,
    ) -> Report {
        let limits = self.report_limits;
        let conflicted: BTreeSet<&RepoPath> = conflicts.iter().map(|c| &c.path).collect();
        // Past the limit, the first in path order: the order in which the
        // refusal of leep_resolve_and_land names the rest.
        let mut named: Vec<&Conflict> = conflicts.iter().collect();
        if named.len() > limits.named {
            named.sort_by(|a, b| a.path.cmp(&b.path));
            named.truncate(limits.named);
        }
        let mut items = Vec::new();
        let mut used = 0usize;
        let mut left_out = 0usize;
        let mut unreadable = Unreadable {
            end: Instant::now() + limits.reading,
            failing: limits.failing,
            sides: 0,
            stopped: None,
        };
        for (i, c) in named.iter().enumerate() {
            // What its text would take at least, from the sizes alone, so
            // the sides of a conflict that cannot fit are not read at all.
            // The first always has its text, so one large conflict stays
            // whole.
            let cost: usize = [&c.base, &c.ours, &c.theirs]
                .iter()
                .filter_map(|f| f.as_ref())
                .map(|f| (f.size as usize).min(MAX_CONFLICT_TEXT))
                .sum::<usize>()
                + c.merged_with_markers.as_ref().map_or(0, String::len);
            let mut item = None;
            let before = unreadable.sides;
            if i == 0 || used + cost <= limits.text {
                let full = json!({
                    "path": c.path.to_string(),
                    "base": self.side_view(c.base.as_ref(), &mut unreadable),
                    "ours": self.side_view(c.ours.as_ref(), &mut unreadable),
                    "theirs": self.side_view(c.theirs.as_ref(), &mut unreadable),
                    "merged_with_markers": c.merged_with_markers,
                });
                // What it takes once escaped, which the sizes do not say.
                let took = serde_json::to_string(&full).map_or(usize::MAX, |t| t.len());
                if i == 0 || used.saturating_add(took) <= limits.text {
                    used = used.saturating_add(took);
                    // The ref's side, shown whole (or shown absent): the
                    // client has seen the file as it is at `ours_at`.
                    match &c.ours {
                        Some(o) if full["ours"]["truncated"] == json!(false) => {
                            self.served_path(&c.path, ours_at, Some(o.content))
                        }
                        None => self.served_path(&c.path, ours_at, None),
                        Some(_) => {}
                    }
                    item = Some(full);
                }
            }
            let mut item = match item {
                Some(full) => full,
                None => {
                    left_out += 1;
                    unreadable.sides = before;
                    json!({
                        "path": c.path.to_string(),
                        "base": side_shape(c.base.as_ref()),
                        "ours": side_shape(c.ours.as_ref()),
                        "theirs": side_shape(c.theirs.as_ref()),
                        "text_left_out": true,
                    })
                }
            };
            // Where the deleting side moved the file (ADR 0147).
            if let Some(r) = &c.renamed {
                item["renamed"] = json!(r);
                rename_fields(&mut item, c, r, ours_at, theirs_at, &conflicted);
            }
            if c.rename_unsearched {
                item["rename_unsearched"] = json!(true);
            }
            items.push(item);
        }
        // The sides' text as returned, and the merge with markers.
        let mut found = Vec::new();
        for item in &items {
            let path = item["path"].as_str().unwrap_or_default();
            for side in ["base", "ours", "theirs"] {
                if let Some(t) = item[side]["text"].as_str() {
                    found.extend(super::hidden::scan_labelled(&format!("{path} ({side})"), t));
                }
            }
            if let Some(m) = item["merged_with_markers"].as_str() {
                found.extend(super::hidden::scan_labelled(&format!("{path} (merged)"), m));
            }
        }
        let clean_count = clean.len();
        let clean_paths: Vec<Value> = clean
            .iter()
            .take(MAX_CLEAN_LISTED)
            .map(|(p, ch)| {
                json!({
                    "path": p.to_string(),
                    "change": if matches!(ch, FileChange::Delete) { "delete" } else { "modify" },
                })
            })
            .collect();
        let read_sides = (left_out > 0 || unreadable.sides > 0).then(|| {
            // The base as the merge took it; without it, the agent asks
            // leep_merge_base, so the report still names the way.
            let base = match unreadable.stopped {
                Some(_) => None,
                None => {
                    let now = Instant::now();
                    let left = unreadable.until(now).saturating_duration_since(now);
                    let asked = self
                        .client
                        .merge_base_once(&ours_at, &theirs_at, false, left);
                    asked.ok()
                }
            }
            .and_then(|m| m.base);
            json!({
                "tool": "leep_read_file",
                "ours": ours_at.to_string(),
                "theirs": theirs_at.to_string(),
                "base": base.map(|b| b.to_string()),
            })
        });
        Report {
            items,
            found,
            clean_paths,
            clean_count,
            left_out,
            unnamed: conflicts.len() - named.len(),
            unreadable: unreadable.sides,
            read_sides,
        }
    }

    fn conflict_report(
        &self,
        target_ref: &str,
        created: ChangesetId,
        onto: ChangesetId,
        conflict_id: &str,
        conflicts: &[Conflict],
        clean: &BTreeMap<RepoPath, FileChange>,
    ) -> ToolResult {
        // The fields keep the merge's names, where `ours` is the ref and
        // `theirs` the agent's own change; the report says so in words.
        let sides = sides_text(target_ref, onto);
        let report = self.conflict_items(conflicts, clean, onto, created);
        let conflicted: BTreeSet<&RepoPath> = conflicts.iter().map(|c| &c.path).collect();
        let listed = if clean.len() > MAX_CLEAN_LISTED {
            format!(
                " (the first {MAX_CLEAN_LISTED} of its {} paths; the rest are kept too)",
                clean.len()
            )
        } else {
            String::new()
        };
        let guidance = if conflicts.is_empty() {
            format!(
                "Nothing was landed: {target_ref} is unchanged. No path conflicts, but a \
                 changeset of your stack clashes with {target_ref} (at {onto}) on its own, \
                 while the stack merges as a whole, so it cannot land one changeset at a time. \
                 `clean_paths` hold the stack's combined change{listed}. To land it as one changeset, \
                 call leep_resolve_and_land with conflict_id \"{conflict_id}\", an empty \
                 `resolutions` list and a `message` describing the whole change. If \
                 leep_resolve_and_land says the conflict is not remembered (the MCP server \
                 restarted), call leep_commit_and_land again with base set to {onto} and ALL \
                 files you meant to change."
            )
        } else {
            format!(
            "Nothing was landed: {target_ref} is unchanged. `ours` is what {target_ref} now has \
             (at {onto}), `theirs` is your change, `base` is the common ancestor. Decide the \
             correct final content for each conflicting path, then call leep_resolve_and_land \
             with conflict_id \"{conflict_id}\" and `resolutions` holding ONLY the conflicting \
             paths (full resolved content, or delete:true). Your changes to the paths in \
             `clean_paths` are kept for you; do not resend them. If leep_resolve_and_land says \
             the conflict is not remembered (the MCP server restarted), call \
             leep_commit_and_land again with base set to {onto} and ALL files you meant to \
             change, keeping {target_ref}'s edits to any of them."
            )
        };
        let mut guidance = match rename_guidance(conflicts, &conflicted, false) {
            Some(rules) => format!("{guidance} {rules}"),
            None => guidance,
        };
        let cli = format!(
            "in a new directory, `leep init DIR`, then in it `leep switch {target_ref}` and \
             `leep merge {created}`, edit each file with conflict markers, `leep resolve PATH`, \
             `leep commit -m MESSAGE` and `leep land`"
        );
        let mut v = json!({
            "status": "conflict",
            "conflict_id": conflict_id,
            "target_ref": target_ref,
            "onto": onto.to_string(),
            "changeset": created.to_string(),
            "conflicts": report.items,
            "clean_paths": report.clean_paths,
        });
        if let Some(more) = report.limits_said(&mut v, conflicts.len(), self.report_limits, &cli) {
            guidance = format!("{guidance} {more}");
        }
        v["guidance"] = json!(guidance);
        if conflicts.is_empty() {
            v["whole_stack"] = json!(true);
        } else {
            v["sides"] = json!(sides);
        }
        let found = &report.found;
        let mut out = ToolOutput::json(v).with_item(report.notice());
        // For clients that read only `structuredContent`; not in the text,
        // which stays the report as it was.
        if let (Some(s), false) = (out.structured.as_mut(), found.is_empty()) {
            s["hidden"] = json!(super::hidden::notice_lines(found));
        }
        out.is_error = true;
        out.text = if conflicts.is_empty() {
            format!("NOT LANDED: conflicts with {target_ref}.\n{}", out.text)
        } else {
            format!(
                "NOT LANDED: conflicts with {target_ref}. {sides}\n{}",
                out.text
            )
        };
        Ok(out)
    }

    /// One side of a conflict as text (capped), a binary marker, or its size
    /// and why it could not be read. Once the server did not answer or still
    /// refused after the client's retries, no more sides are asked for: each
    /// would wait as long again.
    fn side_view(&self, f: Option<&FileInfo>, failed: &mut Unreadable) -> Value {
        let Some(f) = f else {
            return Value::Null;
        };
        let started = Instant::now();
        let until = failed.until(started);
        if failed.stopped.is_none() && started >= until {
            failed.stopped = Some(TIME_UP.into());
        }
        let read = match &failed.stopped {
            Some(why) => Err(format!("not asked for: {why}")),
            None => self
                .read_blob(&self.client.until(until), &f.content)
                .map_err(|e| {
                    let now = Instant::now();
                    failed.failing = failed.failing.saturating_sub(now - started);
                    // Cut off by the limit: what the client saw then (no answer,
                    // no connection) says nothing about the server.
                    if now >= until {
                        failed.stopped = Some(TIME_UP.into());
                        return TIME_UP.into();
                    }
                    let why = super::describe(&e);
                    if e.is_outage() || e.kind() == ErrorKind::RateLimited {
                        failed.stopped = Some(format!("an earlier side failed with: {why}"));
                    }
                    why
                }),
        };
        let bytes = match read {
            Ok(bytes) => bytes,
            Err(why) => {
                failed.sides += 1;
                let mut side = side_shape(Some(f));
                side["unreadable"] = json!(why);
                return side;
            }
        };
        match as_text(&bytes) {
            None => json!({ "binary": true, "size": f.size }),
            Some(t) => {
                let (shown, cut) = truncate(t, MAX_CONFLICT_TEXT);
                json!({ "text": shown, "size": f.size, "truncated": cut })
            }
        }
    }
}

/// The sides of a report that could not be read.
struct Unreadable {
    /// When [`ReportLimits::reading`] is up.
    end: Instant,
    /// What is left of [`ReportLimits::failing`].
    failing: Duration,
    sides: usize,
    /// Why, once no more sides are asked for.
    stopped: Option<String>,
}

/// Why a side is not read once a limit of [`ReportLimits`] is reached.
const TIME_UP: &str = "the time for reading this report's sides ran out";

impl Unreadable {
    /// When a read that starts at `now` is cut off.
    fn until(&self, now: Instant) -> Instant {
        self.end.min(now + self.failing)
    }
}

/// One side of a conflict whose text was left out: its size, and its kind
/// when it is not a regular file; absent is `null`.
fn side_shape(f: Option<&FileInfo>) -> Value {
    match f {
        None => Value::Null,
        Some(f) if f.kind == FileKind::Regular => json!({ "size": f.size }),
        Some(f) => json!({ "size": f.size, "kind": f.kind }),
    }
}

/// Where to begin a conflict whose deleting side moved the file, and whose
/// edit to carry over, as fields of its item. The names are the sides'
/// own, chosen by whoever made them, so they stay in the data and out of
/// the guidance's words. `ours` (the ref) absent: the ref moved the file,
/// so its new file is at `onto` and the agent's edit is in its changeset.
/// `theirs` (the agent) absent: the agent moved it, so its new file is in
/// its changeset and the ref's edit is at `onto`.
fn rename_fields(
    item: &mut Value,
    c: &Conflict,
    r: &ConflictRename,
    ours_at: ChangesetId,
    theirs_at: ChangesetId,
    conflicted: &BTreeSet<&RepoPath>,
) {
    let (start, edit, side) = if c.theirs.is_none() {
        (theirs_at, ours_at, "ours")
    } else {
        (ours_at, theirs_at, "theirs")
    };
    item["start_from"] = json!({ "path": r.to.to_string(), "rev": start.to_string() });
    item["add_edit_of"] = json!({
        "path": c.path.to_string(),
        "rev": edit.to_string(),
        "side": side,
    });
    if conflicted.contains(&r.to) {
        item["to_conflicted"] = json!(true);
    }
}

/// The rules for conflicts with `renamed`, each said once whatever the
/// number of such conflicts, naming fields and no path.
/// `merge`: the sides are two refs (`leep_merge`), not the ref and the
/// agent's change.
pub(super) fn rename_guidance(
    conflicts: &[Conflict],
    conflicted: &BTreeSet<&RepoPath>,
    merge: bool,
) -> Option<String> {
    let moved: Vec<(&Conflict, &ConflictRename)> = conflicts
        .iter()
        .filter_map(|c| Some((c, c.renamed.as_ref()?)))
        .collect();
    if moved.is_empty() {
        return None;
    }
    let mut rules = vec![
        "Where a conflict has `renamed`, one side deleted its `path` and the file looks moved \
         to `renamed.to`, while the other side changed it at `path`: that change is in neither \
         file yet. Read `start_from.path` at `start_from.rev` (leep_read_file), put into it the \
         edit of the side `add_edit_of.side` names (its `add_edit_of.path` at \
         `add_edit_of.rev`, against `base`), send the result as the resolution for \
         `start_from.path`, and resolve `path` with delete:true. A resolution replaces the \
         whole file.",
    ];
    if moved.iter().any(|(c, _)| c.ours.is_none()) {
        rules.push(if merge {
            "Where `ours` is null, `ref` moved the file: `start_from` is its new file there, \
             and the edit to add is the one `from` made."
        } else {
            "Where `ours` is null the ref moved the file: `start_from` is its new file at \
             `onto`, not your old copy, and the edit to add is yours."
        });
    }
    if moved.iter().any(|(c, _)| c.theirs.is_none()) {
        rules.push(if merge {
            "Where `theirs` is null, `from` moved the file: `start_from` is its new file there, \
             and the edit to add is the one `ref` made."
        } else {
            "Where `theirs` is null your change moved the file: `start_from` is your own new \
             file, read at your changeset, and the edit to add is the ref's."
        });
    }
    if moved.iter().any(|(_, r)| conflicted.contains(&r.to)) {
        rules.push(
            "Where a conflict has `to_conflicted`, its `renamed.to` is a conflict of its own: \
             resolve that one first, keeping both sides' content of it, and put the edit on top \
             of that resolution, not on `start_from` alone.",
        );
    }
    if moved.iter().any(|(_, r)| !r.exact || r.also > 0) {
        rules.push(
            "Where `renamed.exact` is false or `renamed.also` is above 0, the file only looks \
             moved: check that `start_from` is the same file before you put the edit there.",
        );
    }
    Some(rules.join(" "))
}

/// A land the pre-flight check stopped.
struct Stop<'a> {
    id: ChangesetId,
    target_ref: &'a str,
    create: bool,
    files: usize,
    /// The notices that stopped it, newest first.
    notices: &'a [Notice],
    /// A changeset stopped before, asked to land again without `force`:
    /// how many of `notices` are new since.
    again: Option<usize>,
    lander: Lander,
    /// A land of it, or of its request, was sent before, and nothing says
    /// what came of it.
    unsure: Option<Unsure>,
}

impl Stop<'_> {
    /// Not landed, which changeset was made, the notices that stopped it
    /// (other agents' words fenced) and exactly how to go on. Not an error
    /// result, like a conflict report: nothing failed, and an agent that
    /// retries blindly is stopped again, never landed.
    fn report(&self) -> ToolOutput {
        let (id, target_ref) = (self.id, self.target_ref);
        let (land_it, change_it) = match self.lander {
            Lander::Commit => (
                format!(
                    "call leep_commit_and_land with changeset: \"{id}\", target_ref: \
                     \"{target_ref}\"{} and force: true",
                    if self.create {
                        ", create_ref: true"
                    } else {
                        ""
                    }
                ),
                "call leep_commit_and_land with the new changes",
            ),
            Lander::Resolve => (
                "call leep_resolve_and_land again with the same arguments and force: true"
                    .to_string(),
                "call leep_resolve_and_land with the new resolutions",
            ),
        };
        let why = match self.again {
            None if self.unsure.is_some() => format!(
                "Changeset {id} was not sent to land now, because the notices below say \
                 other agents' work meets this change."
            ),
            None => format!(
                "Changeset {id} was created but NOT landed, because the notices below say \
                 other agents' work meets this change."
            ),
            Some(new) => format!(
                "Changeset {id} was stopped before and lands only with force: true. The \
                 notices below stopped it ({new} new since)."
            ),
        };
        let list = |sent: &[ChangesetId]| {
            let ids: Vec<String> = sent.iter().map(|id| id.to_string()).collect();
            ids.join(" or ")
        };
        let (now, new_work) = match &self.unsure {
            Some(Unsure { sent, .. }) if sent.is_empty() => (
                format!(
                    "Whether an earlier call with this request_id landed is not known: the log of \
                     {target_ref} could not be read."
                ),
                format!(
                    "Or change your work: if you sent this request before, first make sure that \
                     its change is not in {target_ref} (look for its message with leep_log, rev \
                     \"{target_ref}\", fresh: true), then {change_it}"
                ),
            ),
            Some(Unsure { sent, log_read }) => (
                format!(
                    "The land of changeset {} was sent before and its answer was lost: {}.",
                    list(sent),
                    if *log_read {
                        format!(
                            "the log of {target_ref} does not show it yet, but it MAY STILL LAND"
                        )
                    } else {
                        format!(
                            "the log of {target_ref} could not be read to see whether it \
                             landed; it MAY HAVE LANDED, or may still"
                        )
                    }
                ),
                format!(
                    "Or change your work: first make sure with leep_reflog (ref \
                     \"{target_ref}\") that {} did not land, or the work lands twice, then \
                     {change_it}",
                    list(sent)
                ),
            ),
            None => (
                format!("Nothing was landed: {target_ref} is unchanged."),
                format!("Or change your work and {change_it}"),
            ),
        };
        let guidance = format!(
            "{now} {why} Read them; leep_overlaps \
             lists everything overlapping your work and leep_read_file shows {target_ref} now. \
             Then either land it as it is: {land_it}; that lands this changeset and makes no \
             new one. {new_work}: a new changeset is stopped again by \
             every notice about the files it changes. Calling again without force stops again."
        );
        let mut v = json!({
            "status": "stopped",
            "landed": false,
            "changeset": id.to_string(),
            "target_ref": target_ref,
            "files_changed": self.files,
            "stopped_by": self.notices,
            "guidance": guidance,
        });
        if self.unsure.is_some() {
            v["landed"] = Value::Null;
            v["may_have_landed"] = json!(true);
        }
        let title = match &self.unsure {
            Some(Unsure { log_read: true, .. }) => {
                "STOPPED, but an earlier try MAY STILL LAND (pre-flight check)."
            }
            Some(Unsure { sent, .. }) if sent.is_empty() => {
                "STOPPED; whether an earlier try landed is not known (pre-flight check)."
            }
            Some(_) => "STOPPED, but an earlier try MAY HAVE LANDED (pre-flight check).",
            None => "NOT LANDED: stopped before landing (pre-flight check).",
        };
        let notices = notices_text(
            "Notices about other agents' work near yours that stopped this land",
            self.notices,
        )
        .unwrap_or_default();
        ToolOutput {
            text: format!("{title}\n{guidance}\n\n{notices}"),
            structured: Some(v),
            is_error: false,
            items: Vec::new(),
            meta: None,
        }
    }
}

/// The changeset a `land_id_reused` refusal of `land_id` names: its `land`
/// record, or, from servers older than that field, its text.
fn refused_changeset(refusal: &CliError, land_id: &LandId) -> Option<ChangesetId> {
    if let Some(land) = refusal.land_refusal().filter(|l| &l.land_id == land_id) {
        return Some(land.changeset);
    }
    refusal
        .message()
        .split_once("already landed ")
        .and_then(|(_, rest)| rest.get(..64))
        .and_then(|hex| hex.parse::<ChangesetId>().ok())
}

/// The answer to a landed call, `v`, with `files_changed` set to the count
/// of files the landed changeset changes when that is known, and said
/// plainly when that count is 0.
fn counted(
    mut v: Value,
    changed: Option<usize>,
    target_ref: &str,
    landed: ChangesetId,
) -> ToolOutput {
    if let Some(n) = changed {
        v["files_changed"] = json!(n);
    }
    if changed != Some(0) {
        return ToolOutput::json(v);
    }
    v["nothing_changed"] = json!(true);
    let mut out = ToolOutput::json(v);
    out.text = format!(
        "LANDED, BUT NOTHING CHANGED: every file this call sent was as {target_ref} \
         already had it, so {landed} changes no file.\n{}",
        out.text
    );
    out
}

/// Paths whose change differs between two change maps (content or delete;
/// the kind is ignored, since a retry may infer it differently).
fn differing_paths(
    a: &BTreeMap<RepoPath, FileChange>,
    b: &BTreeMap<RepoPath, FileChange>,
) -> Vec<String> {
    let content = |c: Option<&FileChange>| match c {
        None => None,
        Some(FileChange::Delete) => Some(None),
        Some(FileChange::Modify { content, .. }) => Some(Some(*content)),
    };
    let paths: BTreeSet<&RepoPath> = a.keys().chain(b.keys()).collect();
    paths
        .into_iter()
        .filter(|p| content(a.get(*p)) != content(b.get(*p)))
        .map(|p| p.to_string())
        .collect()
}

/// What became of a change sent whole ([`Server::submit`]).
enum OneCall {
    /// Stored; `first` is the answer to its land, if one was sent and
    /// settled.
    Stored {
        id: ChangesetId,
        first: Option<Result<LandResponse, CliError>>,
    },
    Separately,
}

/// `e`, met while a land sent before is not answered: that one may have
/// happened. `own`: this call's changeset, if it is one that was sent. It
/// may not even be stored yet, when a submit carried both.
fn may_have_landed_too(
    e: &CliError,
    own: Option<ChangesetId>,
    target_ref: &str,
    request_id: Option<&str>,
) -> ToolError {
    let not_found = match own {
        Some(_) => format!(
            " If that changeset is not found, nothing has landed yet, but it still may: look \
             again (leep_reflog, ref \"{target_ref}\") {LOOK_UNTIL} before you make the change \
             anew without its request_id, or the work can land twice."
        ),
        None => String::new(),
    };
    ToolError(format!(
        "{}. {}{not_found}{}",
        super::describe(e),
        may_have_applied(own, target_ref, request_id),
        wait_first(e)
    ))
}

/// That a land may have applied, and how to finish it. Only `own`, a
/// changeset that holds this call's changes, is named: finishing one that
/// an earlier call of the request sent could land other changes than this
/// call's, and drop these without a word. The same call again lands these,
/// or says that the request landed others.
fn may_have_applied(
    own: Option<ChangesetId>,
    target_ref: &str,
    request_id: Option<&str>,
) -> String {
    let what = match own {
        Some(id) => format!("The land of changeset {id}"),
        None => "An earlier land of this request".to_string(),
    };
    let by_id = own.map(|id| {
        format!(
            "all leep_commit_and_land again with changeset: \"{id}\" and target_ref: \
             \"{target_ref}\""
        )
    });
    let finish = match (request_id, by_id) {
        (None, Some(by_id)) => format!("C{by_id} to finish it"),
        (request, by_id) => {
            // Not one the agent gave: the tool derives it again. A call by
            // `changeset` goes on under the request that made it and gives
            // none itself.
            let given = request.is_some_and(|r| !derived_request(r));
            format!(
                "Repeat this same call{}{} to finish it, which says so if the request landed \
                 other changes than this call's",
                if given {
                    " with the same request_id if it gave one"
                } else {
                    ""
                },
                by_id.map(|b| format!(", or c{b},")).unwrap_or_default()
            )
        }
    };
    format!(
        "{what} on {target_ref} may have applied. {finish}; a changeset that already landed is \
         not landed twice."
    )
}

/// Whether a tool made this request id up, for a call that gave none.
fn derived_request(request_id: &str) -> bool {
    ["conflict:", "merge:"]
        .iter()
        .any(|p| request_id.starts_with(p))
}

/// The pause the server asked for, for an error whose own words
/// ([`ToolError`]'s "nothing was done") would be wrong.
pub(super) fn wait_first(e: &CliError) -> String {
    e.retry_after_ms()
        .map(|ms| ms.div_ceil(1000).max(1))
        .map(|s| format!(" Wait about {s}s first (retry_after: {s})."))
        .unwrap_or_default()
}

/// Whether the error of a land leaves open whether it, or a try before it,
/// landed. The server's timeout can cancel a land after it moved the ref. A
/// 409 speaks for the attempt it answers only: a server that gave up on the
/// one coordinating the ref (`forward_failed`), or was told by it of a lost
/// race, may have forwarded the land before (ADR 0059).
fn undecided(e: &CliError) -> bool {
    e.delivery() == Delivery::Lost
        || e.refused().is_none()
            && matches!(
                e.kind(),
                ErrorKind::Timeout
                    | ErrorKind::Unreachable
                    | ErrorKind::Server
                    | ErrorKind::Conflict
            )
}

/// Until when an unanswered land is worth waiting for.
pub(super) const LOOK_UNTIL: &str = "until 10 minutes after it was sent (a server gives up on a \
     land after 5, unless it is set otherwise)";

/// The words after "nothing" for a land the server refused under the land id
/// of one sent before it and not answered: had that one landed, the server
/// would have said so, but it still may.
pub(super) fn landed_yet(sent_before: bool) -> &'static str {
    match sent_before {
        true => "has landed yet, though an earlier try of this land was not answered",
        false => "was landed",
    }
}

/// How [`Server::land_creating_failing`] failed.
pub(super) enum LandFailed {
    /// The land of `sent` (the changeset last sent) failed as the server
    /// said. `sent_before`: a land under the same id was sent before this
    /// call's and not answered.
    Land {
        sent: ChangesetId,
        error: Box<CliError>,
        sent_before: bool,
    },
    /// Before any land was sent, in the tool's own words.
    Said(ToolError),
}

/// What a failed land means for the agent's next call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LandFailure {
    /// Not admitted (ADR 0060): nothing was queued, so the land certainly
    /// did not apply; the agent calls again after `retry_after`.
    NotAdmitted,
    /// Refused for review of `id`. `rejected` when a rejection stands (or
    /// a stored review that cannot be read, which counts as one): asking
    /// again would not help.
    Review {
        id: ChangesetId,
        rejected: bool,
    },
    /// It, or a try before it, may have landed ([`undecided`]).
    MayHaveApplied,
    Other,
}

/// The [`LandFailure`] of the land of `changeset`.
pub(super) fn land_failure(e: &CliError, changeset: ChangesetId) -> LandFailure {
    // First, as such an answer may also say nothing of an attempt before it.
    if undecided(e) {
        return LandFailure::MayHaveApplied;
    }
    if e.refused().is_some() {
        return LandFailure::NotAdmitted;
    }
    if needs_review(e) {
        let id = review_refused(e.message()).unwrap_or(changeset);
        // The server's words for both.
        let m = e.message();
        let rejected = m.contains("rejected by ") || m.contains("that cannot be read");
        return LandFailure::Review { id, rejected };
    }
    LandFailure::Other
}

/// A failed land, with how to finish it safely when it may have applied.
/// `sent_before` as in [`LandFailed::Land`]; `own`: `changeset` is this
/// call's, not one its request landed before.
pub(super) fn land_error(
    e: CliError,
    changeset: ChangesetId,
    target_ref: &str,
    sent_before: bool,
    request_id: Option<&str>,
    own: bool,
) -> ToolError {
    let landed = landed_yet(sent_before);
    match land_failure(&e, changeset) {
        LandFailure::NotAdmitted | LandFailure::Other => e.into(),
        LandFailure::Review { id, rejected: true } => ToolError(format!(
            "{}. Nothing {landed}. Changeset {id} has a rejection that stands for \
             {target_ref}: call leep_review_status (rev \"{id}\", ref \"{target_ref}\") for \
             who rejected it and what to do next.",
            super::describe(&e)
        )),
        LandFailure::Review { id, .. } => {
            // One the request landed before may hold other changes.
            let by_id = match own {
                true => format!(
                    ", or land it with leep_commit_and_land (changeset \"{id}\", target_ref \
                     \"{target_ref}\"); neither makes a new changeset"
                ),
                false => String::new(),
            };
            ToolError(format!(
                "{}. Nothing {landed}. Changeset {id} needs a review before it can land on \
                 {target_ref}: ask for one with leep_review_request (rev \"{id}\", ref \
                 \"{target_ref}\"); leep_review_status shows what each path waits for. Once it \
                 is approved, repeat this same call{by_id}.",
                super::describe(&e)
            ))
        }
        LandFailure::MayHaveApplied => ToolError(format!(
            "{}. {}{}",
            super::describe(&e),
            may_have_applied(own.then_some(changeset), target_ref, request_id),
            wait_first(&e)
        )),
    }
}

/// A land the server refused for review: one an approval can lift, so the
/// same changeset is worth landing again. A rejection is refused the same
/// way and stands until withdrawn.
fn needs_review(e: &CliError) -> bool {
    e.kind() == ErrorKind::User && e.is_server(error_code::NEEDS_REVIEW, NEEDS_REVIEW_MARKER)
}

/// Which side of a conflict is which, in words: the report's fields and
/// markers say `ours` for the ref and `theirs` for the agent's change.
fn sides_text(target_ref: &str, onto: ChangesetId) -> String {
    format!(
        "`ours` (and `<<<<<<< ours`) is {target_ref} as it is now, at {}; `theirs` (and \
         `>>>>>>> theirs`) is YOUR change; `base` (`||||||| original`) is the version both \
         started from.",
        super::short(&onto)
    )
}

/// The changeset a `needs review` refusal names: `changeset ID needs
/// review: ...` in the server's text.
fn review_refused(message: &str) -> Option<ChangesetId> {
    let rest = message.split("changeset ").nth(1)?;
    let (id, after) = rest.split_once(' ')?;
    after
        .starts_with(NEEDS_REVIEW_MARKER)
        .then(|| id.parse().ok())
        .flatten()
}

/// A land refused because the ref does not exist and may not be created.
fn missing_ref(e: &CliError) -> bool {
    e.kind() == ErrorKind::NotFound && e.is_server(error_code::REF_MISSING, MISSING_REF_MARKER)
}

#[cfg(test)]
mod tests {
    use leep_core::api::LandRefusal;

    use super::*;

    #[test]
    fn unknown_arguments_are_refused() {
        let e = parse_args::<Args>(json!({"message":"m","changes":[],"target-ref":"x"}))
            .err()
            .expect("unknown field");
        assert!(
            e.0.starts_with("invalid arguments: unknown field `target-ref`"),
            "{}",
            e.0
        );
        let e = parse_args::<Args>(json!({
            "message": "m",
            "changes": [{ "path": "a", "content": "x", "exec": true }],
        }))
        .err()
        .expect("unknown field in an edit");
        assert!(e.0.contains("unknown field `exec`"), "{}", e.0);
        parse_args::<Args>(json!({"message":"m","changes":[{"path":"a","delete":true}]}))
            .unwrap_or_else(|e| panic!("{}", e.0));
    }

    fn cs(c: char) -> ChangesetId {
        c.to_string().repeat(64).parse().unwrap()
    }

    fn reused_text(id: &LandId, earlier: ChangesetId, requested: ChangesetId) -> String {
        format!(
            "invalid input: land id {id} already landed {earlier}; use a new land id to land \
             {requested}"
        )
    }

    /// The ids of unfinished lands are bounded, and the ones last used stay.
    #[test]
    fn the_land_ids_last_used_are_kept() {
        let s = Server::new(crate::Config {
            server: "http://127.0.0.1:9".into(),
            ..Default::default()
        });
        let key = |n: usize| (cs('a'), format!("work/{n}"));
        let first = s.land_id_for(&key(0), None);
        let second = s.land_id_for(&key(1), None);
        for n in 2..1500 {
            s.land_id_for(&key(n), None);
            assert_eq!(s.land_id_for(&key(0), None), first, "used all the time");
        }
        assert_eq!(s.pending_lands.lock().unwrap().values().count(), 1024);
        assert_ne!(s.land_id_for(&key(1), None), second, "forgotten");
    }

    fn stopped(n: usize, message: &str, request: Option<&str>) -> (Changeset, Stopped) {
        let mut extra = BTreeMap::new();
        if let Some(r) = request {
            extra.insert(EXTRA_AGENT_REQUEST_ID.to_string(), r.to_string());
        }
        let cs = Changeset {
            parents: vec![cs('a')],
            author: "ana".into(),
            timestamp: n as i64,
            message: message.into(),
            changes: BTreeMap::new(),
            extra,
        };
        let id = ChangesetId(Hash::of_blob(format!("{n}{message}").as_bytes()));
        let s = Stopped {
            id,
            target_ref: "main".into(),
            content: timeless(&cs),
            request_id: request.map(str::to_string),
            create: false,
            notices: Vec::new(),
        };
        (cs, s)
    }

    #[test]
    fn a_stopped_changeset_is_reused_only_for_the_same_content() {
        let mut st = StoppedLands::default();
        let (made, s) = stopped(1, "fix", Some("r1"));
        let id = s.id;
        st.remember(s);
        // Another moment, the same content: reused, on its ref only.
        let mut later = made.clone();
        later.timestamp = 99;
        assert_eq!(st.reusable(&later, "main"), Some(id));
        assert_eq!(st.reusable(&later, "feature"), None);
        // Another message or request id is another changeset.
        let mut other = later.clone();
        other.message = "fix it".into();
        assert_eq!(st.reusable(&other, "main"), None);
        let (other, _) = stopped(1, "fix", Some("r2"));
        assert_eq!(st.reusable(&other, "main"), None);
        let (other, _) = stopped(1, "fix", None);
        assert_eq!(st.reusable(&other, "main"), None);
        // At most MAX_STOPPED, the oldest forgotten first.
        for n in 2..=MAX_STOPPED + 1 {
            st.remember(stopped(n, &format!("more {n}"), None).1);
        }
        assert_eq!(st.0.len(), MAX_STOPPED);
        assert_eq!(st.reusable(&later, "main"), None, "the oldest went first");
        assert!(st.find_id(id).is_none());
        let (newest, s) = stopped(MAX_STOPPED + 1, &format!("more {}", MAX_STOPPED + 1), None);
        assert_eq!(st.reusable(&newest, "main"), Some(s.id));
    }

    #[test]
    fn a_reused_land_id_is_read_from_the_record() {
        let id = request_land_id("bob", None, "main", "r1");
        // The record wins over text that names another changeset.
        let e = CliError::user(reused_text(&id, cs('c'), cs('d')))
            .with_server_code(Some(error_code::LAND_ID_REUSED.into()))
            .with_land_refusal(Some(Box::new(LandRefusal {
                land_id: id.clone(),
                changeset: cs('a'),
                landed: Some(cs('b')),
            })));
        assert_eq!(refused_changeset(&e, &id), Some(cs('a')));
        // A reworded message does not matter when the record is there.
        let e = CliError::user("this land id was used before").with_land_refusal(Some(Box::new(
            LandRefusal {
                land_id: id.clone(),
                changeset: cs('a'),
                landed: None,
            },
        )));
        assert_eq!(refused_changeset(&e, &id), Some(cs('a')));
    }

    #[test]
    fn a_reused_land_id_falls_back_to_the_text_of_an_older_server() {
        let id = request_land_id("bob", None, "main", "r1");
        let e = CliError::user(reused_text(&id, cs('a'), cs('d')));
        assert!(e.land_refusal().is_none());
        assert_eq!(refused_changeset(&e, &id), Some(cs('a')));
        // A record for another land id is not this land's: use the text.
        let other = request_land_id("bob", None, "main", "r2");
        let e = e.with_land_refusal(Some(Box::new(LandRefusal {
            land_id: other,
            changeset: cs('b'),
            landed: None,
        })));
        assert_eq!(refused_changeset(&e, &id), Some(cs('a')));
        // Neither record nor text: the caller scans the ref log.
        let e = CliError::user("this land id was used before; use a new land id");
        assert_eq!(refused_changeset(&e, &id), None);
    }
}
