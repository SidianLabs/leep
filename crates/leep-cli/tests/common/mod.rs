//! In-memory mock of the Leep HTTP API: just the endpoints the CLI flows
//! need, enough to exercise commit, checkout and land without a real server.

#![allow(dead_code)]
// Handler-shaped helpers return what the handlers do.
#![allow(clippy::result_large_err)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use leep_core::api::*;
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};

#[derive(Default)]
pub struct Data {
    /// The principal the mock serves as, for whoami and as each ref move's
    /// actor; `None` is `mock`.
    pub principal: Option<String>,
    /// Serve as a server without tokens: no principal, no actors.
    pub no_tokens: bool,
    /// Every request received, as `METHOD /path`, in order.
    pub requests: Vec<String>,
    /// The `Authorization` header of each of [`Data::requests`], if any.
    pub authorizations: Vec<Option<String>>,
    /// Whether each of [`Data::requests`] carried [`GATE_HEADER`], the
    /// header the tests put in `LEEP_EXTRA_HEADERS`.
    pub gate_headers: Vec<bool>,
    /// Leave the last entry out of each diff answer, as a faulty server
    /// might; a client must notice rather than trust it.
    pub diff_drop: bool,
    /// Answer every diff with this status (a 503 as an index behind).
    pub diff_status: Option<u16>,
    /// Never answer a diff: hold it until the client gives up.
    pub diff_hang: bool,
    /// Give the first diff entry this path, its sides keeping theirs.
    pub diff_wrong_entry_path: Option<String>,
    /// Set `next` on every diff answer, as if it went on.
    pub diff_next: bool,
    /// Answer every log with this status (a 503 as an index behind).
    pub log_status: Option<u16>,
    /// Give every changeset a root tree that is not its tree.
    pub wrong_root: bool,
    /// Leave the entry for this path out of each diff answer.
    pub diff_drop_path: Option<String>,
    /// Add an entry no changeset has to each diff answer.
    pub diff_extra: bool,
    /// Called once, at the first blob download (single or batch), then
    /// cleared: a test edits files there, as a user would mid-download.
    #[allow(clippy::type_complexity)]
    pub on_first_blob: Option<Box<dyn FnOnce() + Send>>,
    pub blobs: HashMap<Hash, Vec<u8>>,
    pub changesets: HashMap<ChangesetId, Changeset>,
    pub files: HashMap<ChangesetId, BTreeMap<String, FileInfo>>,
    pub refs: BTreeMap<String, ChangesetId>,
    /// Blobs the server answers with garbage for.
    pub corrupt: HashSet<Hash>,
    /// Blobs the server answers 500 for, like a failing backend.
    pub fail_blobs: HashSet<Hash>,
    /// Blobs the server answers 403 for, like a token that may not read them.
    pub forbid_blobs: HashSet<Hash>,
    /// Blobs the server answers 500 for this many more times before it
    /// answers their bytes, like a transient fault.
    pub flaky_blobs: HashMap<Hash, usize>,
    /// The hash of every blob download asked for, in order.
    pub blob_gets: Vec<Hash>,
    /// Hold every blob download this long before answering, like a slow
    /// link, so tests can see how many the client keeps in flight.
    pub blob_delay: Option<std::time::Duration>,
    /// Hold every `GET /v1/refs/{name}` this long, like a slow server, so a
    /// test can act while a command waits on one.
    pub ref_delay: Option<std::time::Duration>,
    /// Hold every `GET /v1/refs` (the list) this long.
    pub refs_delay: Option<std::time::Duration>,
    /// Hold every `GET /v1/log/{id}` this long, like a server that accepts
    /// the request and is slow to answer it.
    pub log_delay: Option<std::time::Duration>,
    /// Hold only full `GET /v1/log/{id}` requests (no `fields=summary`)
    /// this long: what the merge's revert lookup reads, and not what its
    /// equal-tree look reads.
    pub full_log_delay: Option<std::time::Duration>,
    /// Answer `squashes=1` merge-base requests like a server that counts
    /// squashes (ADR 0129): `bases` names every best common ancestor, where
    /// a squash in [`Data::squash_holds`] holds what it names. Off, the
    /// mock answers like an older server, without `bases`.
    pub count_squashes: bool,
    /// With [`Data::count_squashes`] off, answer `squashes=1` merge-base
    /// requests with `squashes_counted: false`, as a server whose store
    /// marker is not set; off, the mock says nothing, as an older server.
    pub squashes_not_counted: bool,
    /// `(squash, held)`: the squash holds `held` and its ancestors.
    pub squash_holds: Vec<(ChangesetId, ChangesetId)>,
    /// Advertise `review-overlaps` and answer `GET /v1/refs/{name}/overlaps`
    /// with these notices (ADR 0140). `None`: an older server, which
    /// answers that path as a missing ref.
    pub review_overlaps: Option<Vec<Notice>>,
    /// Advertise `line-log` and answer `GET /v1/log/{id}/lines` (ADR 0144)
    /// with these pages: the first without `after`, page `k` for
    /// `after=p{k}`, any other cursor 400. `None`: an older server.
    pub line_log: Option<Vec<LineLogResponse>>,
    /// `pending` in that answer: the server is still comparing some refs.
    pub overlaps_pending: bool,
    /// Hold only the overlaps answer this long, like a server that accepts
    /// the request and is slow to answer it.
    pub overlaps_delay: Option<std::time::Duration>,
    /// Blob downloads being answered now, and the most there have been.
    pub blob_gets_in_flight: usize,
    pub max_blob_gets_in_flight: usize,
    /// Every hash received by `PUT /v1/blobs/{hash}`, in order.
    pub puts: Vec<Hash>,
    /// Answer 500 to every blob upload once this many have been stored, to
    /// test that a failed upload stops the commit.
    pub fail_puts_after: Option<usize>,
    /// `(path, raw query string)` of every log, blame and provenance request.
    pub queries: Vec<(String, String)>,
    /// Every signature request received, with the changeset it was posted to.
    pub signatures: Vec<(ChangesetId, AddSignatureRequest)>,
    /// Answer `POST /v1/changesets` with this id, whatever it stored, as a
    /// lying server would.
    pub create_answer: Option<ChangesetId>,
    /// Serve every changeset not in this set with another message: those
    /// made after a test set it.
    pub reword_new_reads: Option<HashSet<ChangesetId>>,
    /// Change the copy a rebase makes before it is stored under its own id,
    /// as a server that copies dishonestly would.
    pub copy_tamper: Option<fn(&mut Changeset)>,
    /// The same for the changeset a merge makes.
    pub merge_tamper: Option<fn(&mut Changeset)>,
    /// Refs that refuse to land a changeset without a recorded signature,
    /// like a server started with `--require-signatures`.
    pub require_signed: HashSet<String>,
    /// Make `POST /v1/rebase` answer 500, to test that a failed sync leaves
    /// the working copy alone.
    pub fail_rebase: bool,
    /// `(changeset, onto)` of every rebase request received.
    pub rebases: Vec<(ChangesetId, ChangesetId)>,
    /// Ref log, oldest first; `seq` is the index plus one.
    pub reflog: Vec<RefLogEntry>,
    /// Answer merge conflicts without the `clean` map, like a server that
    /// predates it.
    pub omit_merge_clean: bool,
    /// Every merge request received.
    pub merges: Vec<MergeRequest>,
    /// Cap every log, search and ref log page at this many items and answer
    /// `next` cursors (decimal offsets), like a server's per-request cap.
    pub page_cap: Option<usize>,
    /// Answer every files or diff request that has both `limit` and `after`
    /// with 400 `cursor_unrepresentable`, as if the previous page ended at a
    /// path too long for a cursor.
    pub long_path_cursor: bool,
    /// Refuse an unsigned land with an error `code` and a message without
    /// the marker text, so only the code can tell why. Off, the mock is a
    /// server from before codes.
    pub codes: bool,
    /// Take only full ids in `/v1/log/{id}` and `/v1/changesets/{id}`,
    /// like a server from before ADR 0082, which answers 400 for a name.
    pub ids_only: bool,
    /// Every changeset read by `GET /v1/changesets/{id}`, as asked for.
    pub changeset_reads: Vec<String>,
    /// `GET /v1/resolve/{rev}` requests answered.
    pub resolves: usize,
    /// The `{id}` of every `GET /v1/log/{id}`, as asked for.
    pub log_heads: Vec<String>,
    /// `(changeset, verdict)` of every review posted, by reviewer `mock`.
    pub reviews: Vec<(ChangesetId, leep_core::review::Verdict)>,
    /// The comment of each entry of `reviews`, in the same order, for
    /// `GET /v1/changesets/{id}/reviews`.
    pub review_comments: Vec<String>,
    /// Write land conflicts diff3 style, with the base between the sides as
    /// `||||||| original`, as the real server does.
    pub diff3: bool,
    /// Answer a delete against a change with no text merge, as the real
    /// server does, instead of markers around one empty side.
    pub plain_delete_conflicts: bool,
    /// Name an exact move as one 90% similar, as the real server names a
    /// move with an edit: named, but not followed (ADR 0147, step 2).
    pub renames_similar: bool,
    /// Answer 500 to every files request, like a server going down between
    /// two of a command's calls.
    pub fail_files: bool,
    /// Report `on_refs` in review answers: the refs whose first-parent
    /// chain holds the changeset (ADR 0087). Off, the mock is an older
    /// server.
    pub report_on_refs: bool,
    /// What a reject or withdrawal answers as `taken_back`.
    pub taken_back: Vec<ChangesetId>,
    /// Refs that refuse (422 `needs_review`) to land a changeset whose
    /// newest review is not an approval, like a server with a review policy.
    pub require_review: HashSet<String>,
    /// Most origins (`leep.rebased_from`) those refs read: a changeset that
    /// names more is refused (422 `invalid`) whatever its reviews.
    pub max_origins: Option<usize>,
    /// Owners, and the `OWNERS` files naming them, that review status
    /// reports for every path.
    pub review_owners: (Vec<String>, Vec<String>),
    /// `review_required` of every review status (`None`: an older server).
    pub review_required: Option<bool>,
    /// Hold every review status this long, like a slow server.
    pub review_status_delay: Option<std::time::Duration>,
    /// Changesets whose review status stays pending whatever their
    /// reviews, like a path that waits for a second owner.
    pub review_pending: HashSet<ChangesetId>,
    /// A standing rejection by another reviewer, by changeset.
    pub review_rejected_by: HashMap<ChangesetId, String>,
    /// `refused` of these changesets' review status.
    pub review_refused: HashMap<ChangesetId, String>,
    /// Review requests `GET /v1/review-requests` lists (by `changeset`
    /// only) and `GET /v1/review-requests/{id}` answers.
    pub review_requests: Vec<ReviewRequestEntry>,
    /// The lines `GET /v1/blame` answers, each from the asked changeset;
    /// `None` is one line, `hello`.
    pub blame_lines: Option<Vec<String>>,
    /// Answer a blame of a path the changeset has no file at with 404,
    /// worded as the server words it.
    pub blame_checks_paths: bool,
    /// Every `POST /v1/notes` body, in order; `GET /v1/notes` lists them.
    pub notes: Vec<AddNoteRequest>,
    /// Answer a note the same as one already written with that one and
    /// `repeat`, as a server does within its window (ADR 0098).
    pub repeat_notes: bool,
    /// The query of every `GET /v1/notes`, in order.
    pub note_queries: Vec<HashMap<String, String>>,
    /// Judge note staleness only at refs, as a server before ADR 0115: a
    /// `ref=` that is a changeset id is 404.
    pub notes_refs_only: bool,
    /// Staleness by the `ref=` a listing sends: the ids stale there; a
    /// `ref` not named leaves every note's staleness unknown.
    pub notes_stale_at: HashMap<String, Vec<u64>>,
    /// The parameters of every `GET /v1/notes`, in order, repeats kept.
    pub note_query_pairs: Vec<Vec<(String, String)>>,
    /// Refuse a repeated `path` with a 400, as a server from before they
    /// could repeat does.
    pub notes_one_path: bool,
    /// Answer `GET /v1/notes` only after this long.
    pub notes_delay: Option<std::time::Duration>,
    /// What `GET /v1/notices` answers, every time.
    pub notices: Vec<Notice>,
    /// Name the version and the features of `GET /v1/ready` in the headers
    /// of every answer, as a real server does (ADR 0120). Off by default:
    /// a client keeps what it saw for its whole process, so only tests
    /// that run the binary should turn it on.
    pub feature_headers: bool,
    /// With `feature_headers`, send the version header alone, as a proxy
    /// that drops the features header would.
    pub features_header_dropped: bool,
    /// Advertise `blob-batch` in `GET /v1/ready` and answer `POST
    /// /v1/blobs/batch` (ADR 0111). Off, the mock is an older server.
    pub batch: bool,
    /// Most blobs one batch answer carries, to make the client ask again.
    pub batch_cap: Option<usize>,
    /// With `batch`, also advertise `blob-batch-zstd` and answer a request
    /// that names `zstd` in version 2, every blob that packs as a zstd
    /// record (ADR 0148).
    pub batch_zstd: bool,
    /// The `encodings` of every batch request received.
    pub batch_encodings: Vec<Vec<String>>,
    /// Blobs whose zstd frame is damaged inside, its framing intact.
    pub zstd_damaged: HashSet<Hash>,
    /// Blobs whose zstd frame unpacks past the length its record states.
    pub zstd_long: HashSet<Hash>,
    /// The hashes of every batch request received.
    pub batches: Vec<Vec<Hash>>,
    /// Advertise `blob-upload-batch` in `GET /v1/ready` and take `POST
    /// /v1/blobs/upload` (ADR 0134). Off, the route answers a bare 404, as
    /// an older server behind a proxy would.
    pub upload_batch: bool,
    /// Advertise `submit` and take `POST /v1/submit` without a land
    /// (ADR 0150); clients learn of it with `feature_headers`.
    pub submit: bool,
    /// Answer this many more submits 429, storing nothing.
    pub submit_limited: usize,
    /// Answer every submit with this status and a plain-text body, like a
    /// proxy that does not let the path through.
    pub submit_refuse: Option<u16>,
    /// Submits received, refused ones included.
    pub submits: usize,
    /// Answer this many more `PUT /v1/blobs/{hash}` 429, storing nothing.
    pub puts_limited: usize,
    /// Refuse this many more of them as with the server's body budget spent.
    pub puts_no_room: usize,
    /// Answer every batch upload with this status and a plain-text body,
    /// like a proxy that refuses the path or the size.
    pub upload_refuse: Option<u16>,
    /// Hold every batch upload this long before answering.
    pub upload_delay: Option<std::time::Duration>,
    /// Read this many batch uploads more and never answer them, so their
    /// client gives up, as on a link too slow for them; later ones are
    /// answered at once. Unlike pacing a link, it does not depend on how
    /// fast the runner is, or on a body the client gave up on still being
    /// read out of the socket's buffer.
    pub upload_hang: usize,
    /// Answer a batch with a stored count one short.
    pub upload_short: bool,
    /// Refuse this many batch uploads more with a 413, then take them, so
    /// one batch goes to single PUTs while the others are in flight. Each
    /// refusal waits until a second batch has arrived: answered sooner, it
    /// would send a batch not yet sent to single PUTs too, on a slow runner.
    pub upload_refuse_next: usize,
    /// Batch uploads whose body was read.
    pub uploads_arrived: usize,
    /// Answer every `PUT /v1/blobs/{hash}` with this status, storing
    /// nothing.
    pub put_refuse: Option<u16>,
    /// Hold every single blob PUT this long before answering.
    pub put_delay: Option<std::time::Duration>,
    /// Batch uploads held by `upload_hang`.
    pub uploads_hung: usize,
    /// The hashes of every batch upload received, refused ones included.
    pub uploads: Vec<Vec<Hash>>,
    /// `GET /v1/ready` requests answered.
    pub ready_calls: usize,
    /// A gateway in front of the server, answering in its place.
    pub gateway: Option<Gateway>,
    /// Blob reads the [`Gateway::BlobsPage`] gateway answered.
    pub gateway_blob_pages: usize,
    /// How blob downloads (`GET /v1/blobs/{hash}`, `POST /v1/blobs/batch`)
    /// fail, like a server that is down, frozen or slow.
    pub blob_fault: Option<BlobFault>,
    /// Faults for one blob's `GET`, one per request in order; once they
    /// are used up, [`Data::blob_fault`] applies.
    pub blob_faults: HashMap<Hash, std::collections::VecDeque<BlobFault>>,
    /// Requests being answered now, and the most there were at once.
    pub in_flight: usize,
    pub max_in_flight: usize,
    /// Each request whose path and query contain the first string is held
    /// this long before it is answered: the first match only.
    pub held: Vec<(String, std::time::Duration)>,
    /// Each request's path and query, and when it came.
    pub request_times: Vec<(String, std::time::Instant)>,
    /// `(part, n, secs)`: the next `n` reads whose path and query contain
    /// `part` are answered 429 with `Retry-After: secs`.
    pub busy_on: Vec<(String, usize, u64)>,
    /// Reads whose path and query contain this are refused as with the
    /// server's body budget spent.
    pub no_room_on: Option<String>,
    /// This many more reads (`GET`s) are answered 429, with
    /// [`Data::busy_retry_after`] as `Retry-After`, like a busy server.
    pub busy_reads: usize,
    /// Seconds a busy answer asks to wait; none when `None`.
    pub busy_retry_after: Option<u64>,
    /// Pauses of [`BlobFault::StallOnce`] answers that are over.
    pub stalls_ended: usize,
    /// Answer `GET /v1/refs` and `GET /v1/refs/{name}` with this status.
    pub ref_reads_fail: Option<u16>,
    /// Cut the answers of those reads halfway, like a lost connection.
    pub ref_reads_cut: bool,
    /// Advertise `land-id`, and answer a land whose id was seen with that
    /// land's result (ADR 0057).
    pub land_ids: bool,
    pub land_answers: HashMap<String, LandResponse>,
    /// Advertise `land-check` and answer `POST /v1/land/check` (ADR 0060
    /// section 3) as the land would, moving and storing nothing.
    pub land_check: bool,
    /// Also advertise `land-check-conflicts-first` and honour the field:
    /// a check refused for review that would conflict answers the
    /// conflicts with `refused` (ADR 0060, amendment of 2026-12-27).
    pub land_check_first: bool,
    /// Hold every land check this long, like a slow server.
    pub land_check_delay: Option<std::time::Duration>,
    /// Answer every land check with this status.
    pub land_check_fail: Option<StatusCode>,
    /// Hold every `GET /v1/ready` this long, like a slow server.
    pub ready_delay: Option<std::time::Duration>,
    /// Every land check body received, in order.
    pub land_checks: Vec<LandCheckRequest>,
    /// Fields added to a landed answer, as a newer server sends them
    /// (`moved`, `skipped`; ADR 0135). None: the answer as an older server
    /// sends it.
    pub land_extra: Option<serde_json::Value>,
    /// The whole answer to a land, sent without landing anything (an answer
    /// that names an earlier copy, say).
    pub land_fixed: Option<serde_json::Value>,
    /// What a `squash_of` claim on a create meets (ADR 0129): `None` a
    /// server from before, which ignores it; `Some(true)` one that keeps
    /// it; `Some(false)` one that refuses it with a 400.
    pub squash_claims: Option<bool>,
    /// Every claim received, in order.
    pub claims: Vec<ChangesetId>,
    /// Apply this many more lands but answer them 500, like a server killed
    /// between the two.
    pub lose_land_answers: usize,
    /// Apply this many more ref swaps but answer them 500.
    pub lose_cas_answers: usize,
    /// Answer this many more refused ref swaps 500 instead of 409.
    pub lose_cas_refusals: usize,
    /// Refuse this many more ref swaps with a 429 of leep-server's own
    /// (a `leep-` header, a long Retry-After), before doing anything.
    pub busy_cas: usize,
    /// Answer this many more ref swaps with a 500 of leep-server's own,
    /// doing nothing.
    pub fail_cas_leep: usize,
    /// Answer this many more ref swaps 408 with a `Leep-Version` header,
    /// not carried out, as leep-server stops a request at its time limit.
    pub time_out_cas_leep: usize,
    /// Run once when a merge is asked for, as another client would that
    /// moves a ref after this one read it.
    pub on_merge: Option<fn(&mut Data)>,
    /// Run once after a ref log page is read, as another client would that
    /// moves a ref while this one reads its log.
    pub on_reflog: Option<fn(&mut Data)>,
    /// Answer `GET /v1/whoami` 404, like a server older than it.
    pub no_whoami: bool,
    /// Answer `GET /v1/merge-base` 500.
    pub fail_merge_base: bool,
    /// Answer `GET /v1/changesets/{id}/review-status` 500.
    pub fail_review_status: bool,
    /// `GET /v1/sessions?session=KEY`: the base of each session key.
    pub session_bases: HashMap<String, ChangesetId>,
    /// `POST /v1/sessions`: the key of each session start or update, in
    /// order.
    pub declared: Vec<String>,
    /// Keep this many more session starts but answer them 500, like a
    /// server that lost its database's answer to the commit.
    pub lose_session_answers: usize,
    /// Refuse session starts with this status, keeping nothing.
    pub refuse_sessions: Option<u16>,
    /// Run on each session start before it is answered, as something else
    /// happening meanwhile on the client's machine.
    pub on_session: Option<Box<dyn Fn() + Send>>,
    /// Refuse note writes with this status, keeping nothing.
    pub refuse_notes: Option<u16>,
    /// The `Leep-Refused` value those two refusals carry, if any: the
    /// server's word that nothing was done.
    pub refused_header: Option<&'static str>,
    /// Answer `GET /v1/file/{id}` 500.
    pub fail_file_reads: bool,
}

pub type Shared = Arc<Mutex<Data>>;

pub struct Mock {
    pub url: String,
    pub data: Shared,
}

impl Data {
    /// Whether `of`'s history (not `of` itself) holds `id`, walked
    /// iteratively.
    fn has_ancestor(&self, of: &Changeset, id: &ChangesetId) -> bool {
        let mut todo: Vec<ChangesetId> = of.parents.clone();
        let mut seen = HashSet::new();
        while let Some(c) = todo.pop() {
            if c == *id {
                return true;
            }
            if seen.insert(c) {
                if let Some(cs) = self.changesets.get(&c) {
                    todo.extend(cs.parents.iter().copied());
                }
            }
        }
        false
    }

    /// Who [`Data::principal`] and [`Data::no_tokens`] make the caller.
    pub fn caller(&self) -> Option<String> {
        if self.no_tokens {
            return None;
        }
        Some(self.principal.clone().unwrap_or_else(|| "mock".into()))
    }

    pub fn insert(&mut self, cs: Changeset) -> ChangesetId {
        let mut files = cs
            .parents
            .first()
            .map(|p| self.files[p].clone())
            .unwrap_or_default();
        for (path, ch) in &cs.changes {
            match ch {
                FileChange::Modify {
                    content,
                    kind,
                    size,
                } => {
                    files.insert(
                        path.to_string(),
                        FileInfo {
                            path: path.clone(),
                            content: *content,
                            kind: *kind,
                            size: *size,
                        },
                    );
                }
                FileChange::Delete => {
                    files.remove(path.as_str());
                }
            }
        }
        let id = cs.id();
        self.files.insert(id, files);
        self.changesets.insert(id, cs);
        id
    }

    /// Conflict markers for text, `None` (no text merge) if a side has a NUL
    /// or, with [`Data::plain_delete_conflicts`], deleted the file.
    pub fn markers(&self, ours: &Option<FileInfo>, theirs: &Option<FileInfo>) -> Option<String> {
        if self.plain_delete_conflicts && (ours.is_none() || theirs.is_none()) {
            return None;
        }
        let binary = |f: &Option<FileInfo>| {
            f.as_ref()
                .is_some_and(|f| self.blobs[&f.content].contains(&0))
        };
        if binary(ours) || binary(theirs) {
            return None;
        }
        Some(format!(
            "<<<<<<< ours\n{}=======\n{}>>>>>>> theirs\n",
            self.text(ours),
            self.text(theirs)
        ))
    }

    /// [`Data::markers`] with the base section when `diff3` is set.
    pub fn markers3(
        &self,
        base: &Option<FileInfo>,
        ours: &Option<FileInfo>,
        theirs: &Option<FileInfo>,
    ) -> Option<String> {
        let two = self.markers(ours, theirs)?;
        if !self.diff3 {
            return Some(two);
        }
        Some(two.replacen(
            "=======\n",
            &format!("||||||| original\n{}=======\n", self.text(base)),
            1,
        ))
    }

    /// Move a ref and log it, like the real server does in one step.
    pub fn set_ref(
        &mut self,
        name: &str,
        new: Option<ChangesetId>,
        op: &str,
        message: Option<String>,
    ) {
        let old = match new {
            Some(id) => self.refs.insert(name.to_string(), id),
            None => self.refs.remove(name),
        };
        let seq = self.reflog.len() as u64 + 1;
        self.reflog.push(RefLogEntry {
            seq,
            name: name.to_string(),
            old,
            new,
            time: 1_760_000_000 + seq as i64,
            actor: self.caller(),
            operation: op.to_string(),
            message,
            land_id: None,
            land_changeset: None,
        });
    }

    pub fn text(&self, f: &Option<FileInfo>) -> String {
        f.as_ref()
            .map(|f| String::from_utf8_lossy(&self.blobs[&f.content]).into_owned())
            .unwrap_or_default()
    }
}

/// Bearer tokens the mock accepts; `None` leaves it open.
#[derive(Clone)]
pub struct Tokens {
    pub write: &'static str,
    pub read: &'static str,
}

/// The header name the tests give `LEEP_EXTRA_HEADERS`, with a made-up value.
pub const GATE_HEADER: &str = "x-made-up-gate";

/// How [`Data::blob_fault`] answers blob downloads.
#[derive(Clone, Debug)]
pub enum BlobFault {
    /// A 502 from the proxy for this many more downloads, then answers.
    Down(usize),
    /// A 502 after this long.
    LateDown(std::time::Duration),
    /// Never answers.
    Frozen,
    /// The answer in pieces of this many bytes, one each `every`.
    Trickle {
        piece: usize,
        every: std::time::Duration,
    },
    /// The next answer stops halfway for `pause`, then ends; the others
    /// are whole. [`Data::stalls_ended`] counts the pauses over, whether
    /// or not the client still reads.
    StallOnce { pause: std::time::Duration },
    /// Every answer sends this many bytes, then nothing more.
    StallAfter(usize),
}

/// Answers [`Data::busy_reads`] reads as busy, and applies
/// [`Data::blob_faults`] for the blob asked, else [`Data::blob_fault`], to
/// blob downloads, and [`Data::busy_cas`], [`Data::fail_cas_leep`] and
/// [`Data::time_out_cas_leep`] to ref swaps.
async fn blob_faults(
    State(s): State<Shared>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    use std::time::Duration;
    let path = req.uri().path().to_string();
    if req.method() == axum::http::Method::POST && path.starts_with("/v1/refs/") {
        let mut d = s.lock().unwrap();
        let answer = if d.busy_cas > 0 {
            d.busy_cas -= 1;
            Some((StatusCode::TOO_MANY_REQUESTS, "over the rate"))
        } else if d.fail_cas_leep > 0 {
            d.fail_cas_leep -= 1;
            Some((StatusCode::INTERNAL_SERVER_ERROR, "storage failed"))
        } else if d.time_out_cas_leep > 0 {
            d.time_out_cas_leep -= 1;
            Some((StatusCode::REQUEST_TIMEOUT, "request timed out"))
        } else {
            None
        };
        if let Some((code, msg)) = answer {
            let mut r = err(code, msg).into_response();
            let h = r.headers_mut();
            h.insert("leep-version", "0.0.1".parse().unwrap());
            h.insert("retry-after", "3600".parse().unwrap());
            return r;
        }
    }
    if req.method() == axum::http::Method::GET {
        let mut d = s.lock().unwrap();
        let uri = req.uri().to_string();
        if let Some(b) = d
            .busy_on
            .iter_mut()
            .find(|(k, n, _)| *n > 0 && uri.contains(k.as_str()))
        {
            b.1 -= 1;
            let mut r = err(StatusCode::TOO_MANY_REQUESTS, "over the rate").into_response();
            r.headers_mut()
                .insert("retry-after", b.2.to_string().parse().unwrap());
            return r;
        }
        if d.no_room_on.as_ref().is_some_and(|k| uri.contains(k)) {
            let mut r = err(StatusCode::SERVICE_UNAVAILABLE, "server busy").into_response();
            let h = r.headers_mut();
            h.insert("retry-after", "1".parse().unwrap());
            h.insert("leep-refused", "body-budget".parse().unwrap());
            return r;
        }
        if d.busy_reads > 0 {
            d.busy_reads -= 1;
            let mut r = err(StatusCode::TOO_MANY_REQUESTS, "over the rate").into_response();
            if let Some(secs) = d.busy_retry_after {
                r.headers_mut()
                    .insert("retry-after", secs.to_string().parse().unwrap());
            }
            return r;
        }
    }
    if req.method() == axum::http::Method::PUT && path.starts_with("/v1/blobs/") {
        let mut d = s.lock().unwrap();
        if d.puts_no_room > 0 {
            d.puts_no_room -= 1;
            let mut r = err(StatusCode::SERVICE_UNAVAILABLE, "server busy").into_response();
            let h = r.headers_mut();
            h.insert("retry-after", "0".parse().unwrap());
            h.insert("leep-refused", "body-budget".parse().unwrap());
            return r;
        }
    }
    let get = req.method() == axum::http::Method::GET && path.starts_with("/v1/blobs/");
    let download = get || (req.method() == axum::http::Method::POST && path == "/v1/blobs/batch");
    let fault = {
        let mut d = s.lock().unwrap();
        let own = path
            .strip_prefix("/v1/blobs/")
            .and_then(|h| h.parse::<Hash>().ok())
            .filter(|_| get)
            .and_then(|h| d.blob_faults.get_mut(&h).and_then(|q| q.pop_front()));
        match own {
            Some(f) => Some(f),
            None => {
                let f = d.blob_fault.clone().filter(|_| download);
                match &f {
                    Some(BlobFault::Down(n)) => {
                        d.blob_fault = n.checked_sub(1).filter(|&n| n > 0).map(BlobFault::Down);
                    }
                    Some(BlobFault::StallOnce { .. }) => d.blob_fault = None,
                    _ => {}
                }
                f
            }
        }
    };
    let hour = Duration::from_secs(3600);
    // How the answer is cut: the sizes of its pieces (the last one takes
    // the rest), the pause before each later piece, and whether its end
    // is counted in `stalls_ended`.
    let (cut, every, counted): (Vec<usize>, Duration, bool) = match fault {
        None => return next.run(req).await,
        Some(BlobFault::Down(_)) => {
            return (StatusCode::BAD_GATEWAY, "502 Bad Gateway").into_response();
        }
        Some(BlobFault::LateDown(after)) => {
            tokio::time::sleep(after).await;
            return (StatusCode::BAD_GATEWAY, "502 Bad Gateway").into_response();
        }
        Some(BlobFault::Frozen) => {
            tokio::time::sleep(hour).await;
            return StatusCode::GATEWAY_TIMEOUT.into_response();
        }
        Some(BlobFault::Trickle { piece, every }) => (vec![piece], every, false),
        Some(BlobFault::StallOnce { pause }) => (vec![], pause, true),
        Some(BlobFault::StallAfter(n)) => (vec![n.max(1), usize::MAX], hour, false),
    };
    let resp = next.run(req).await;
    let (mut parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let chunks: Vec<Bytes> = match cut.as_slice() {
        [] => {
            let half = bytes.len() / 2;
            vec![bytes.slice(..half), bytes.slice(half..)]
        }
        [piece] => bytes.chunks(*piece).map(Bytes::copy_from_slice).collect(),
        [first, _] => {
            let at = (*first).min(bytes.len().saturating_sub(1));
            vec![bytes.slice(..at), bytes.slice(at..)]
        }
        _ => unreachable!(),
    };
    if counted {
        // A client gone drops the body unread, so the pause is timed apart.
        let state = s.clone();
        tokio::spawn(async move {
            tokio::time::sleep(every).await;
            state.lock().unwrap().stalls_ended += 1;
        });
    }
    let stream = futures_util::stream::unfold(
        (chunks.into_iter(), true),
        move |(mut c, first)| async move {
            let next = c.next()?;
            if !first {
                tokio::time::sleep(every).await;
            }
            Some((Ok::<_, std::convert::Infallible>(next), (c, false)))
        },
    );
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    axum::response::Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

/// Records every request in `Data::requests`, auth refusals included.
async fn log_request(
    State(s): State<Shared>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let line = format!("{} {}", req.method(), req.uri().path());
    let auth = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let uri = req.uri().to_string();
    let hold = {
        let mut d = s.lock().unwrap();
        d.requests.push(line);
        d.authorizations.push(auth);
        d.gate_headers.push(req.headers().contains_key(GATE_HEADER));
        d.request_times
            .push((uri.clone(), std::time::Instant::now()));
        d.in_flight += 1;
        d.max_in_flight = d.max_in_flight.max(d.in_flight);
        d.held
            .iter()
            .find(|(k, _)| uri.contains(k.as_str()))
            .map(|(_, t)| *t)
    };
    // A client that gives up drops this future: the count goes down all
    // the same.
    let _in_flight = InFlight(s.clone());
    if let Some(t) = hold {
        tokio::time::sleep(t).await;
    }
    next.run(req).await
}

/// One request in [`Data::in_flight`], until dropped.
struct InFlight(Shared);

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut d = self.0.lock().unwrap_or_else(|e| e.into_inner());
        d.in_flight = d.in_flight.saturating_sub(1);
    }
}

/// The token the auth gate answers "token expired" for.
pub const EXPIRED_TOKEN: &str = "expired-token";

/// Mirrors the real server: 401 without a valid token, 403 for a read token
/// on anything but GET and `POST /v1/blobs/missing`.
async fn gate(
    State(t): State<Tokens>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let got = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let mutating =
        req.method() != axum::http::Method::GET && req.uri().path() != "/v1/blobs/missing";
    match got {
        Some(g) if g == t.write => next.run(req).await,
        Some(g) if g == t.read && !mutating => next.run(req).await,
        Some(g) if g == t.read => {
            err(StatusCode::FORBIDDEN, "token lacks write access").into_response()
        }
        // A token past its expiry, as servers before error codes say it.
        Some(EXPIRED_TOKEN) => err(
            StatusCode::UNAUTHORIZED,
            "authentication required: token expired",
        )
        .into_response(),
        _ => err(StatusCode::UNAUTHORIZED, "missing or invalid bearer token").into_response(),
    }
}

impl Mock {
    pub fn start() -> Mock {
        Self::start_with(None)
    }

    pub fn start_with_auth(tokens: Tokens) -> Mock {
        Self::start_with(Some(tokens))
    }

    fn start_with(tokens: Option<Tokens>) -> Mock {
        let data: Shared = Arc::default();
        // Every test sees the real server's answer to a delete against a
        // change.
        data.lock().unwrap().plain_delete_conflicts = true;
        let router = Router::new()
            .route("/v1/blobs/missing", post(missing))
            .route("/v1/blobs/{hash}", put(put_blob).get(get_blob))
            .route("/v1/changesets", post(create))
            .route("/v1/changesets/{id}", get(get_changeset))
            .route("/v1/rebase", post(rebase))
            .route("/v1/merge", post(merge))
            .route(
                "/v1/changesets/{id}/signatures",
                post(add_signature).get(list_signatures),
            )
            .route(
                "/v1/changesets/{id}/reviews",
                post(add_review).get(list_reviews),
            )
            .route("/v1/changesets/{id}/review-status", get(review_status))
            .route("/v1/refs", get(list_refs))
            .route("/v1/refs/{*name}", get(get_ref).post(cas_ref))
            .route("/v1/reflog", get(reflog_all))
            .route("/v1/reflog/{*name}", get(reflog_one))
            .route("/v1/resolve/{*rev}", get(resolve))
            .route("/v1/resolve-prefix/{prefix}", get(resolve_prefix))
            .route("/v1/merge-base", get(merge_base))
            .route("/v1/sessions", get(sessions).post(declare_session))
            .route("/v1/notices", get(notices_now))
            .route("/v1/files/{id}", get(files))
            .route("/v1/file/{id}", get(file))
            .route("/v1/log/{id}", get(log))
            .route("/v1/log/{id}/lines", get(log_lines))
            .route("/v1/diff", get(diff))
            .route("/v1/last-change/{id}", get(last_change))
            .route("/v1/blame/{id}", get(blame))
            .route("/v1/provenance/{id}", get(provenance))
            .route("/v1/search/{id}", get(search))
            .route("/v1/land", post(land))
            .route("/v1/land/check", post(land_check))
            .route("/v1/review-requests", get(list_review_requests))
            .route("/v1/review-requests/{id}", get(get_review_request))
            .route("/v1/notes", get(list_notes).post(add_note))
            .route("/v1/ready", get(ready))
            .route("/v1/whoami", get(whoami))
            .route("/v1/blobs/batch", post(blob_batch))
            .route("/v1/blobs/upload", post(blob_upload))
            .route("/v1/submit", post(submit));
        let router = router
            .layer(axum::middleware::from_fn_with_state(
                data.clone(),
                feature_headers,
            ))
            .layer(axum::middleware::from_fn_with_state(
                data.clone(),
                blob_faults,
            ));
        let app = match tokens {
            Some(t) => router.layer(axum::middleware::from_fn_with_state(t, gate)),
            None => router,
        }
        .layer(axum::middleware::from_fn_with_state(
            data.clone(),
            log_request,
        ))
        .layer(axum::middleware::from_fn(echo_request_id))
        .layer(axum::middleware::from_fn_with_state(data.clone(), gateway))
        .with_state(data.clone());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let l = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(l, app).await.unwrap();
            });
        });
        Mock {
            url: format!("http://{addr}"),
            data,
        }
    }

    /// Create a changeset on top of `parent` from `(path, content, kind)`
    /// triples and point `main` at it.
    pub fn seed(
        &self,
        parent: Option<ChangesetId>,
        files: &[(&str, &str, FileKind)],
        deletes: &[&str],
    ) -> ChangesetId {
        self.seed_on("main", parent, files, deletes)
    }

    /// [`Mock::seed`] for another ref, leaving `main` where it is.
    pub fn seed_on(
        &self,
        name: &str,
        parent: Option<ChangesetId>,
        files: &[(&str, &str, FileKind)],
        deletes: &[&str],
    ) -> ChangesetId {
        self.seed_as(name, "seed", parent, files, deletes)
    }

    /// [`Mock::seed_on`] with a commit message.
    pub fn seed_as(
        &self,
        name: &str,
        message: &str,
        parent: Option<ChangesetId>,
        files: &[(&str, &str, FileKind)],
        deletes: &[&str],
    ) -> ChangesetId {
        let mut d = self.data.lock().unwrap();
        let mut changes = BTreeMap::new();
        for (p, body, kind) in files {
            let h = Hash::of_blob(body.as_bytes());
            d.blobs.insert(h, body.as_bytes().to_vec());
            changes.insert(
                RepoPath::new(*p).unwrap(),
                FileChange::Modify {
                    content: h,
                    kind: *kind,
                    size: body.len() as u64,
                },
            );
        }
        for p in deletes {
            changes.insert(RepoPath::new(*p).unwrap(), FileChange::Delete);
        }
        let id = d.insert(Changeset {
            parents: parent.into_iter().collect(),
            author: "seed".into(),
            timestamp: 1,
            message: message.into(),
            changes,
            extra: BTreeMap::new(),
        });
        d.refs.insert(name.into(), id);
        id
    }
}

type Resp<T> = Result<Json<T>, (StatusCode, Json<ErrorResponse>)>;

/// `status` as the real server sends it; a 503 is an index behind (ADR
/// 0058), which a client that waits for indexes retries in a second.
fn status_err(status: u16) -> (StatusCode, Json<ErrorResponse>) {
    let code = StatusCode::from_u16(status).unwrap();
    let mut body = ErrorResponse::new("failed");
    if status == 503 {
        body.indexing = Some(leep_core::api::IndexingInfo {
            kind: "history-tree-v4".into(),
            behind: 3,
            retry_after_ms: 1000,
        });
        body.code = Some("indexing".into());
    }
    (code, Json(body))
}

/// A failed ref read, as a server that cannot reach its database answers
/// (without `Retry-After`, so a client asks once).
fn ref_read_failure(status: u16) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut body = ErrorResponse::new("the database is unavailable");
    body.code = Some("unavailable".into());
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

fn status_answer(status: u16) -> axum::response::Response {
    use axum::response::IntoResponse;
    status_err(status).into_response()
}

fn err(code: StatusCode, msg: &str) -> (StatusCode, Json<ErrorResponse>) {
    (code, Json(ErrorResponse::new(msg)))
}

/// The identity [`Data::caller`] names: the mock checks tokens only at its
/// gate.
async fn whoami(State(s): State<Shared>) -> Resp<serde_json::Value> {
    let d = s.lock().unwrap();
    if d.no_whoami {
        return Err(err(StatusCode::NOT_FOUND, "not found"));
    }
    Ok(match d.caller() {
        Some(name) => Json(serde_json::json!({"name": name, "role": "write", "kind": "user"})),
        None => Json(serde_json::json!({"name": null, "role": null})),
    })
}

async fn missing(
    State(s): State<Shared>,
    Json(r): Json<MissingBlobsRequest>,
) -> Json<MissingBlobsResponse> {
    let d = s.lock().unwrap();
    Json(MissingBlobsResponse {
        missing: r
            .hashes
            .into_iter()
            .filter(|h| !d.blobs.contains_key(h))
            .collect(),
    })
}

async fn put_blob(
    State(s): State<Shared>,
    Path(hash): Path<String>,
    body: Bytes,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    let h: Hash = hash
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad hash"))?;
    if Hash::of_blob(&body) != h {
        return Err(err(StatusCode::BAD_REQUEST, "hash mismatch"));
    }
    let (delay, refuse) = {
        let d = s.lock().unwrap();
        (d.put_delay, d.put_refuse)
    };
    if let Some(t) = delay {
        tokio::time::sleep(t).await;
    }
    if let Some(status) = refuse {
        return Err(err(StatusCode::from_u16(status).unwrap(), "refused"));
    }
    let mut d = s.lock().unwrap();
    if d.puts_limited > 0 {
        d.puts_limited -= 1;
        return Err(err(StatusCode::TOO_MANY_REQUESTS, "over the rate"));
    }
    if d.fail_puts_after.is_some_and(|n| d.puts.len() >= n) {
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "blob store failed"));
    }
    d.puts.push(h);
    d.blobs.insert(h, body.to_vec());
    Ok(StatusCode::NO_CONTENT)
}

async fn get_blob(
    State(s): State<Shared>,
    Path(hash): Path<String>,
) -> Result<Vec<u8>, (StatusCode, Json<ErrorResponse>)> {
    let h: Hash = hash
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad hash"))?;
    let hook = s.lock().unwrap().on_first_blob.take();
    if let Some(f) = hook {
        f();
    }
    let delay = {
        let mut d = s.lock().unwrap();
        d.blob_gets_in_flight += 1;
        d.max_blob_gets_in_flight = d.max_blob_gets_in_flight.max(d.blob_gets_in_flight);
        d.blob_delay
    };
    if let Some(t) = delay {
        tokio::time::sleep(t).await;
    }
    let mut d = s.lock().unwrap();
    d.blob_gets_in_flight -= 1;
    d.blob_gets.push(h);
    if let Some(n) = d.flaky_blobs.get_mut(&h).filter(|n| **n > 0) {
        *n -= 1;
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "blob store hiccup"));
    }
    if d.corrupt.contains(&h) {
        return Ok(b"definitely not the right bytes".to_vec());
    }
    if d.fail_blobs.contains(&h) {
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "blob store failed"));
    }
    if d.forbid_blobs.contains(&h) {
        return Err(err(StatusCode::FORBIDDEN, "token may not read this"));
    }
    d.blobs
        .get(&h)
        .cloned()
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such blob"))
}

async fn create(
    State(s): State<Shared>,
    Query(q): Query<leep_core::api::CreateChangesetQuery>,
    Json(cs): Json<Changeset>,
) -> Resp<CreateChangesetResponse> {
    let mut d = s.lock().unwrap();
    let claim = match (d.squash_claims, q.squash_of) {
        (Some(keeps), Some(tip)) => {
            d.claims.push(tip);
            if !keeps {
                let why = format!("squash_of={tip}: the squash would hold too much");
                return Err(err(StatusCode::BAD_REQUEST, &why));
            }
            Some(tip)
        }
        _ => None,
    };
    for p in &cs.parents {
        if !d.changesets.contains_key(p) {
            return Err(err(StatusCode::BAD_REQUEST, "unknown parent"));
        }
    }
    for ch in cs.changes.values() {
        if let FileChange::Modify { content, .. } = ch {
            if !d.blobs.contains_key(content) {
                return Err(err(StatusCode::BAD_REQUEST, "missing blob"));
            }
        }
    }
    let id = d.insert(cs);
    let id = d.create_answer.unwrap_or(id);
    Ok(Json(CreateChangesetResponse {
        id,
        notices: vec![],
        squash_of: claim,
    }))
}

/// Records the verdict as reviewer `mock`.
async fn add_review(
    State(s): State<Shared>,
    Path(id): Path<String>,
    Json(req): Json<AddReviewRequest>,
) -> Resp<AddReviewResponse> {
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    let mut d = s.lock().unwrap();
    if !d.changesets.contains_key(&id) {
        return Err(err(StatusCode::NOT_FOUND, "no such changeset"));
    }
    // Tests may push to `reviews` alone; keep the comments in step.
    let n = d.reviews.len();
    d.review_comments.resize(n, String::new());
    d.reviews.push((id, req.verdict));
    d.review_comments.push(req.comment.clone());
    let taken_back = if req.verdict == leep_core::review::Verdict::Approve {
        vec![]
    } else {
        d.taken_back.clone()
    };
    Ok(Json(AddReviewResponse {
        reviewer: "mock".into(),
        verdict: req.verdict,
        on_refs: on_refs(&d, id),
        taken_back,
    }))
}

/// The newest verdict reviewer `mock` posted on the changeset, if any.
async fn list_reviews(State(s): State<Shared>, Path(id): Path<String>) -> Resp<ReviewsResponse> {
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    let d = s.lock().unwrap();
    let reviews = d
        .reviews
        .iter()
        .enumerate()
        .rev()
        .find(|(_, (c, _))| *c == id)
        .map(|(i, (_, verdict))| {
            ReviewEntry::from(leep_core::review::Review {
                reviewer: "mock".into(),
                verdict: *verdict,
                comment: d.review_comments.get(i).cloned().unwrap_or_default(),
                timestamp: 0,
            })
        })
        .into_iter()
        .collect();
    Ok(Json(ReviewsResponse { reviews, via: None }))
}

fn on_refs(d: &Data, id: ChangesetId) -> Vec<String> {
    if !d.report_on_refs {
        return vec![];
    }
    d.refs
        .iter()
        .filter(|(_, head)| {
            let mut cur = Some(**head);
            while let Some(c) = cur {
                if c == id {
                    return true;
                }
                cur = d
                    .changesets
                    .get(&c)
                    .and_then(|cs| cs.parents.first().copied());
            }
            false
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// A server without owners: every changed path needs one approval from
/// anyone; the latest verdict counts.
async fn review_status(
    State(s): State<Shared>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Resp<ReviewStatusResponse> {
    use leep_core::review::Verdict;
    let delay = s.lock().unwrap().review_status_delay;
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    let d = s.lock().unwrap();
    if d.fail_review_status {
        return Err(err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "review status failed",
        ));
    }
    let cs = d
        .changesets
        .get(&id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?;
    let last = d
        .reviews
        .iter()
        .rev()
        .find(|(c, _)| *c == id)
        .map(|(_, v)| *v);
    let (owners, owners_files) = d.review_owners.clone();
    let (mut rule, ok, mut no) = match last {
        Some(Verdict::Approve) => ("owner", vec!["mock".to_string()], vec![]),
        Some(Verdict::Reject) => ("rejected", vec![], vec!["mock".to_string()]),
        _ => ("pending", vec![], vec![]),
    };
    if let Some(by) = d.review_rejected_by.get(&id) {
        rule = "rejected";
        no.push(by.clone());
    } else if d.review_pending.contains(&id) && rule == "owner" {
        rule = "pending";
    }
    let refused = d.review_refused.get(&id).cloned();
    let paths: Vec<PathReview> = cs
        .changes
        .keys()
        .map(|p| PathReview {
            approvable: None,
            unreadable_by: Vec::new(),
            path: p.clone(),
            rule: rule.into(),
            owners: owners.clone(),
            approved_by: ok.clone(),
            rejected_by: no.clone(),
            carried_from: None,
            carried_rule: None,
            carry: None,
            owners_files: owners_files.clone(),
            carry_source: None,
        })
        .collect();
    Ok(Json(ReviewStatusResponse {
        review_required: d.review_required,
        changeset: id,
        target_ref: q.get("ref").cloned().unwrap_or_else(|| "main".into()),
        approved: refused.is_none() && (rule == "owner" || paths.is_empty()),
        paths,
        on_refs: on_refs(&d, id),
        refused,
        origins: Vec::new(),
    }))
}

/// Records the request; the tests verify the signature themselves.
async fn add_signature(
    State(s): State<Shared>,
    Path(id): Path<String>,
    Json(req): Json<AddSignatureRequest>,
) -> Resp<AddSignatureResponse> {
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    let mut d = s.lock().unwrap();
    if !d.changesets.contains_key(&id) {
        return Err(err(StatusCode::NOT_FOUND, "no such changeset"));
    }
    d.signatures.push((id, req));
    Ok(Json(AddSignatureResponse {
        key_id: "mockkey".into(),
        name: "mock".into(),
    }))
}

async fn list_signatures(
    State(s): State<Shared>,
    Path(id): Path<String>,
) -> Resp<SignaturesResponse> {
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    let d = s.lock().unwrap();
    Ok(Json(SignaturesResponse {
        signatures: d
            .signatures
            .iter()
            .filter(|(c, _)| *c == id)
            .map(|(_, r)| SignatureInfo {
                key_id: "mockkey".into(),
                name: "mock".into(),
                public_key: r.public_key.clone(),
            })
            .collect(),
        verified: true,
        via: None,
    }))
}

async fn get_ref(State(s): State<Shared>, Path(name): Path<String>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let (delay, overlaps_delay) = {
        let d = s.lock().unwrap();
        (d.ref_delay, d.overlaps_delay)
    };
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    if let (Some(d), true) = (overlaps_delay, name.ends_with("/overlaps")) {
        tokio::time::sleep(d).await;
    }
    let (fail, cut) = {
        let d = s.lock().unwrap();
        (d.ref_reads_fail, d.ref_reads_cut)
    };
    if let Some(status) = fail {
        return ref_read_failure(status);
    }
    if cut {
        let whole = Json(RefResponse {
            name: name.clone(),
            target: None,
        })
        .into_response();
        return cut_body(whole).await;
    }
    let d = s.lock().unwrap();
    if let (Some(base), Some(notices)) = (name.strip_suffix("/overlaps"), &d.review_overlaps) {
        if let Some(head) = d.refs.get(base).copied() {
            return Json(ReviewOverlapsResponse {
                head: Some(head),
                notices: notices.clone(),
                pending: d.overlaps_pending,
            })
            .into_response();
        }
    }
    let target = d.refs.get(&name).copied();
    Json(RefResponse { name, target }).into_response()
}

async fn list_refs(State(s): State<Shared>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let delay = s.lock().unwrap().refs_delay;
    if let Some(t) = delay {
        tokio::time::sleep(t).await;
    }
    let (fail, cut) = {
        let d = s.lock().unwrap();
        (d.ref_reads_fail, d.ref_reads_cut)
    };
    if let Some(status) = fail {
        return ref_read_failure(status);
    }
    let whole = Json(RefsResponse {
        refs: s.lock().unwrap().refs.clone(),
    })
    .into_response();
    if cut {
        return cut_body(whole).await;
    }
    whole
}

/// Mirrors the server's ref rules: valid names, and tags never move.
async fn cas_ref(
    State(s): State<Shared>,
    Path(name): Path<String>,
    Json(r): Json<CasRefRequest>,
) -> Result<(StatusCode, Json<CasRefResponse>), (StatusCode, Json<ErrorResponse>)> {
    if r.new.is_some() {
        leep_core::refname::validate(&name)
            .map_err(|e| err(StatusCode::BAD_REQUEST, &e.to_string()))?;
    }
    if leep_core::refname::is_tag(&name) && r.expected.is_some() && r.new.is_some() {
        return Err(err(StatusCode::BAD_REQUEST, "tag is immutable"));
    }
    let mut d = s.lock().unwrap();
    let current = d.refs.get(&name).copied();
    if current != r.expected && d.lose_cas_refusals > 0 {
        d.lose_cas_refusals -= 1;
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "killed"));
    }
    if current != r.expected {
        return Ok((
            StatusCode::CONFLICT,
            Json(CasRefResponse { ok: false, current }),
        ));
    }
    if let Some(new) = r.new {
        if d.require_signed.contains(&name) && !d.signatures.iter().any(|(c, _)| *c == new) {
            return Err(err(
                StatusCode::BAD_REQUEST,
                &format!("changeset {new} is not signed by a trusted key"),
            ));
        }
        // As the server's policy asks of a swap what it asks of a land.
        let approved = d
            .reviews
            .iter()
            .rev()
            .find(|(c, _)| *c == new)
            .is_some_and(|(_, v)| *v == leep_core::review::Verdict::Approve);
        if d.require_review.contains(&name) && !approved {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(
                    ErrorResponse::new(format!(
                        "changeset {new} {}",
                        leep_core::review::NEEDS_REVIEW_MARKER
                    ))
                    .with_code(error_code::NEEDS_REVIEW),
                ),
            ));
        }
    }
    d.set_ref(
        &name,
        r.new,
        r.operation.as_deref().unwrap_or("cas"),
        r.message,
    );
    if d.lose_cas_answers > 0 {
        d.lose_cas_answers -= 1;
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "killed"));
    }
    Ok((
        StatusCode::OK,
        Json(CasRefResponse {
            ok: true,
            current: r.new,
        }),
    ))
}

#[derive(serde::Deserialize)]
struct LogParams {
    before: Option<u64>,
    limit: Option<usize>,
    after: Option<String>,
}

/// `items[offset..]` cut to `limit` (and the page cap), with the next
/// offset as the cursor if more remain.
fn page<T>(d: &Data, items: Vec<T>, limit: usize, after: Option<&str>) -> (Vec<T>, Option<String>) {
    let offset: usize = after.map_or(0, |a| a.parse().expect("fake cursor"));
    let size = d.page_cap.map_or(limit, |c| c.min(limit));
    let rest = items.len().saturating_sub(offset);
    let out: Vec<T> = items.into_iter().skip(offset).take(size).collect();
    let next = (d.page_cap.is_some() && rest > size).then(|| (offset + size).to_string());
    (out, next)
}

fn reflog_page(d: &mut Data, name: Option<&str>, q: LogParams) -> Json<RefLogResponse> {
    let all: Vec<RefLogEntry> = d
        .reflog
        .iter()
        .rev()
        .filter(|e| q.before.is_none_or(|b| e.seq < b))
        .filter(|e| name.is_none_or(|n| e.name == n))
        .cloned()
        .collect();
    let (entries, next) = page(d, all, q.limit.unwrap_or(50), q.after.as_deref());
    if let Some(hook) = d.on_reflog.take() {
        hook(d);
    }
    Json(RefLogResponse { entries, next })
}

async fn reflog_all(State(s): State<Shared>, Query(q): Query<LogParams>) -> Json<RefLogResponse> {
    reflog_page(&mut s.lock().unwrap(), None, q)
}

async fn reflog_one(
    State(s): State<Shared>,
    Path(name): Path<String>,
    Query(q): Query<LogParams>,
) -> Json<RefLogResponse> {
    reflog_page(&mut s.lock().unwrap(), Some(&name), q)
}

/// A ref or full id, then git-style suffixes walked one parent at a time
/// (ADR 0064), like the real server.
async fn resolve(State(s): State<Shared>, Path(rev): Path<String>) -> Resp<ResolveResponse> {
    let mut d = s.lock().unwrap();
    d.resolves += 1;
    Ok(Json(ResolveResponse {
        id: resolve_in(&d, &rev)?,
    }))
}

/// `{id}` of `/v1/log` and `/v1/changesets`: a full id, or (unless
/// `ids_only`) a revision, with whether it was one.
fn head_of(d: &Data, s: &str) -> Result<(ChangesetId, bool), (StatusCode, Json<ErrorResponse>)> {
    if let Ok(id) = s.parse::<ChangesetId>() {
        if s.len() == 64 {
            return Ok((id, false));
        }
    }
    if d.ids_only {
        return Err(err(StatusCode::BAD_REQUEST, "bad id"));
    }
    Ok((resolve_in(d, s)?, true))
}

fn with_resolved<T: serde::Serialize>(
    r: Resp<T>,
    id: ChangesetId,
    resolved: bool,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut resp = r.into_response();
    if resolved {
        resp.headers_mut()
            .insert(RESOLVED_HEADER, id.to_string().parse().unwrap());
    }
    resp
}

fn resolve_in(d: &Data, rev: &str) -> Result<ChangesetId, (StatusCode, Json<ErrorResponse>)> {
    use leep_core::revision::{self, Step};
    let name = |n: &str| {
        d.refs.get(n).copied().or_else(|| {
            n.parse::<ChangesetId>()
                .ok()
                .filter(|id| n.len() == 64 && d.changesets.contains_key(id))
        })
    };
    let missing = || err(StatusCode::NOT_FOUND, &format!("unknown revision {rev:?}"));
    if let Some(id) = name(rev) {
        return Ok(id);
    }
    let (base, steps) = match revision::parse(rev) {
        Ok(Some(p)) => p,
        Ok(None) => return Err(missing()),
        Err(e) => return Err(err(StatusCode::BAD_REQUEST, &e.to_string())),
    };
    let mut id = name(base).ok_or_else(missing)?;
    for step in steps {
        let (nth, times) = match step {
            Step::Parent(0) => continue,
            Step::Parent(n) => (n as usize - 1, 1),
            Step::Ancestor(n) => (0, n),
        };
        for _ in 0..times {
            id = *d.changesets[&id].parents.get(nth).ok_or_else(missing)?;
        }
    }
    Ok(id)
}

/// Like the real server: one match, 400 with the candidates, or 404.
async fn resolve_prefix(
    State(s): State<Shared>,
    Path(prefix): Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let p = match leep_core::prefix::IdPrefix::parse(&prefix) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, &e.to_string()).into_response(),
    };
    let d = s.lock().unwrap();
    let mut found: Vec<ChangesetId> = d
        .changesets
        .keys()
        .filter(|id| p.matches(id))
        .copied()
        .collect();
    found.sort();
    match found.len() {
        0 => err(StatusCode::NOT_FOUND, "no changeset id starts with it").into_response(),
        1 => Json(ResolvePrefixResponse { id: found[0] }).into_response(),
        n => (
            StatusCode::BAD_REQUEST,
            Json(AmbiguousPrefixResponse {
                error: format!(
                    "invalid input: short id {p} is ambiguous: it matches {n} changesets"
                ),
                candidates: found,
                truncated: false,
                code: None,
            }),
        )
            .into_response(),
    }
}

fn ancestors(d: &Data, from: ChangesetId) -> Vec<ChangesetId> {
    let mut seen = vec![from];
    let mut i = 0;
    while i < seen.len() {
        for p in &d.changesets[&seen[i]].parents {
            if !seen.contains(p) {
                seen.push(*p);
            }
        }
        i += 1;
    }
    seen
}

#[derive(serde::Deserialize)]
struct BaseQuery {
    a: ChangesetId,
    b: ChangesetId,
    squashes: Option<String>,
}

/// `from` and its ancestors, with what the squashes among them hold.
fn holds(d: &Data, from: ChangesetId) -> HashSet<ChangesetId> {
    let mut all: HashSet<ChangesetId> = HashSet::new();
    let mut todo = vec![from];
    while let Some(c) = todo.pop() {
        if !all.insert(c) {
            continue;
        }
        todo.extend(d.changesets[&c].parents.iter().copied());
        todo.extend(
            d.squash_holds
                .iter()
                .filter(|(s, _)| *s == c)
                .map(|(_, h)| *h),
        );
    }
    all
}

/// Every best common ancestor of `a` and `b`, counting squash holds: the
/// common ones no other common one descends from.
fn best_bases(d: &Data, a: ChangesetId, b: ChangesetId) -> Vec<ChangesetId> {
    let (ha, hb) = (holds(d, a), holds(d, b));
    let common: Vec<ChangesetId> = ha.intersection(&hb).copied().collect();
    let mut out: Vec<ChangesetId> = common
        .iter()
        .copied()
        .filter(|c| {
            !common
                .iter()
                .any(|o| o != c && ancestors(d, *o).contains(c))
        })
        .collect();
    out.sort();
    out
}

/// The notices the test put in [`Data::notices`].
async fn notices_now(State(s): State<Shared>) -> Json<NoticesResponse> {
    Json(NoticesResponse {
        notices: s.lock().unwrap().notices.clone(),
    })
}

/// The first of `a`'s ancestors (nearest first) that `b` also has.
/// `GET /v1/sessions`: the session of the `session` key, if it has a base.
async fn sessions(
    State(s): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
) -> Resp<leep_core::api::SessionsResponse> {
    let d = s.lock().unwrap();
    let key = q.get("session").cloned().unwrap_or_default();
    let sessions = d
        .session_bases
        .get(&key)
        .map(|base| session_entry(&key, *base))
        .into_iter()
        .collect();
    Ok(Json(leep_core::api::SessionsResponse {
        sessions,
        next: None,
        notices: vec![],
    }))
}

/// The one session of `key` the mock keeps, from `base`.
fn session_entry(key: &str, base: ChangesetId) -> leep_core::api::SessionEntry {
    leep_core::api::SessionEntry {
        id: 1,
        principal: "tester".into(),
        session: key.into(),
        agent_model: None,
        untrusted: Default::default(),
        task_key: None,
        target_ref: Some("main".into()),
        base: Some(base),
        head: None,
        origin: "cli".into(),
        state: "active".into(),
        stale: false,
        created: 0,
        last_seen: 0,
        expires: None,
        ended: None,
        landed_as: None,
        scope: vec![],
        claims: vec![],
        touched: vec![],
    }
}

/// An error answer of `code` for a refused write, with
/// [`Data::refused_header`] as `Leep-Refused` when set.
fn refusal(d: &Data, code: u16) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut resp = err(StatusCode::from_u16(code).unwrap(), "refused").into_response();
    if let Some(why) = d.refused_header {
        resp.headers_mut()
            .insert(REFUSED_HEADER, axum::http::HeaderValue::from_static(why));
    }
    resp
}

/// `POST /v1/sessions`: keeps the key's session, as the server does keyed
/// by (principal, key), unless [`Data::refuse_sessions`] refuses it.
async fn declare_session(
    State(s): State<Shared>,
    Json(req): Json<leep_core::api::DeclareSessionRequest>,
) -> Result<Json<leep_core::api::DeclareSessionResponse>, axum::response::Response> {
    use axum::response::IntoResponse;
    let mut d = s.lock().unwrap();
    d.declared.push(req.session.clone());
    if let Some(f) = &d.on_session {
        f();
    }
    if let Some(code) = d.refuse_sessions {
        return Err(refusal(&d, code));
    }
    let kept = d.session_bases.get(&req.session).copied();
    let base = req
        .base
        .or(kept)
        .unwrap_or_else(|| ChangesetId(Hash::of_blob(b"no base")));
    d.session_bases.insert(req.session.clone(), base);
    if d.lose_session_answers > 0 {
        d.lose_session_answers -= 1;
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "killed").into_response());
    }
    Ok(Json(leep_core::api::DeclareSessionResponse {
        session: session_entry(&req.session, base),
        created: kept.is_none(),
        notices: vec![],
    }))
}

async fn merge_base(
    State(s): State<Shared>,
    Query(q): Query<BaseQuery>,
) -> Resp<MergeBaseResponse> {
    let d = s.lock().unwrap();
    if d.fail_merge_base {
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "merge-base failed"));
    }
    for id in [q.a, q.b] {
        if !d.changesets.contains_key(&id) {
            return Err(err(StatusCode::NOT_FOUND, "no such changeset"));
        }
    }
    let theirs = ancestors(&d, q.b);
    let base = ancestors(&d, q.a).into_iter().find(|c| theirs.contains(c));
    let counting = d.count_squashes && matches!(q.squashes.as_deref(), Some("1" | "true"));
    let bases = if counting {
        best_bases(&d, q.a, q.b)
    } else {
        Vec::new()
    };
    // As the server names it: a squash on either side that holds the one
    // counted base, when that is not the plain one.
    let squash = match bases.as_slice() {
        [held] if Some(*held) != base => {
            let (a, b) = (ancestors(&d, q.a), ancestors(&d, q.b));
            d.squash_holds
                .iter()
                .find(|(s, h)| h == held && (a.contains(s) || b.contains(s)))
                .map(|(s, _)| *s)
        }
        _ => None,
    };
    Ok(Json(MergeBaseResponse {
        base,
        bases,
        squash,
        squashes_counted: if counting {
            Some(true)
        } else {
            (d.squashes_not_counted && matches!(q.squashes.as_deref(), Some("1" | "true")))
                .then_some(false)
        },
    }))
}

/// A page of a files or diff request: under `page_cap` and with `limit`,
/// offsets as cursors; without `limit`, everything after `after`, as a real
/// server answers.
fn path_page<T>(d: &Data, items: Vec<T>, q: &HashMap<String, String>) -> (Vec<T>, Option<String>) {
    let after = q.get("after").map(String::as_str);
    match q.get("limit") {
        Some(l) => page(d, items, l.parse().expect("numeric limit"), after),
        None => {
            let offset: usize = after.map_or(0, |a| a.parse().expect("fake cursor"));
            (items.into_iter().skip(offset).collect(), None)
        }
    }
}

/// Under `long_path_cursor`, the refusal of a later files or diff page, as
/// a real server refuses a page past a path too long for a cursor.
fn long_path_refusal(
    d: &Data,
    q: &HashMap<String, String>,
) -> Option<(StatusCode, Json<ErrorResponse>)> {
    let refused = d.long_path_cursor && q.contains_key("limit") && q.contains_key("after");
    refused.then(|| {
        let msg = format!(
            "path \"long\" {}",
            leep_core::api::CURSOR_UNREPRESENTABLE_MARKER
        );
        (
            StatusCode::BAD_REQUEST,
            Json(
                ErrorResponse::new(msg)
                    .with_code(leep_core::api::error_code::CURSOR_UNREPRESENTABLE),
            ),
        )
    })
}

/// One file's bytes at a changeset, its kind in `x-leep-kind`, as the
/// server sends them.
async fn file(
    State(s): State<Shared>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    Query(q): Query<HashMap<String, String>>,
) -> Result<([(&'static str, String); 1], Vec<u8>), (StatusCode, Json<ErrorResponse>)> {
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    let mut d = s.lock().unwrap();
    record(&mut d, "file", &raw);
    if d.fail_file_reads {
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "file read failed"));
    }
    let path = q.get("path").map(String::as_str).unwrap_or("");
    let missing = || err(StatusCode::NOT_FOUND, "no such file");
    let f = d
        .files
        .get(&id)
        .and_then(|all| all.values().find(|f| f.path.as_str() == path))
        .cloned()
        .ok_or_else(missing)?;
    let data = d.blobs.get(&f.content).cloned().ok_or_else(missing)?;
    let kind = serde_json::to_value(f.kind)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    Ok(([("x-leep-kind", kind)], data))
}

async fn files(
    State(s): State<Shared>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    Query(q): Query<HashMap<String, String>>,
) -> Resp<FilesResponse> {
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    let mut d = s.lock().unwrap();
    record(&mut d, "files", &raw);
    if d.fail_files {
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "files failed"));
    }
    let all = d
        .files
        .get(&id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?;
    let prefix = q.get("prefix").map(String::as_str).unwrap_or("");
    let matching: Vec<FileInfo> = all
        .values()
        .filter(|f| f.path.is_within(prefix))
        .cloned()
        .collect();
    if let Some(e) = long_path_refusal(&d, &q) {
        return Err(e);
    }
    let (files, next) = path_page(&d, matching, &q);
    Ok(Json(FilesResponse { files, next }))
}

fn generation(d: &Data, id: ChangesetId) -> u64 {
    // Longest parent chain; fine for the tiny histories the tests build.
    let mut best = 0;
    let mut stack = vec![(id, 1u64)];
    while let Some((c, g)) = stack.pop() {
        best = best.max(g);
        for p in &d.changesets[&c].parents {
            stack.push((*p, g + 1));
        }
    }
    best
}

async fn get_changeset(
    State(s): State<Shared>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut d = s.lock().unwrap();
    d.changeset_reads.push(id.clone());
    match head_of(&d, &id) {
        Ok((id, resolved)) => with_resolved(changeset_info(&d, id), id, resolved),
        Err(e) => {
            use axum::response::IntoResponse;
            e.into_response()
        }
    }
}

/// The root tree of `id`'s files, as the real server's `TreeNode`s give
/// it. Built here by recursion on the first path component, apart from
/// the client's own (bottom-up) builder, so each checks the other.
fn root_tree(d: &Data, id: ChangesetId) -> Hash {
    if d.wrong_root {
        return Hash::of_blob(b"not this tree");
    }
    fn node(files: Vec<(&str, &FileInfo)>) -> Hash {
        use leep_core::tree::{TreeEntry, TreeNode};
        let mut n = TreeNode::default();
        let mut dirs: BTreeMap<&str, Vec<(&str, &FileInfo)>> = BTreeMap::new();
        for (p, f) in files {
            match p.split_once('/') {
                None => {
                    n.entries.insert(
                        p.to_string(),
                        TreeEntry::File {
                            content: f.content,
                            kind: f.kind,
                            size: f.size,
                        },
                    );
                }
                Some((dir, rest)) => dirs.entry(dir).or_default().push((rest, f)),
            }
        }
        for (dir, sub) in dirs {
            n.entries
                .insert(dir.to_string(), TreeEntry::Dir { tree: node(sub) });
        }
        n.hash()
    }
    d.files.get(&id).map_or(Hash::of_blob(b""), |files| {
        node(files.iter().map(|(p, f)| (p.as_str(), f)).collect())
    })
}

fn changeset_info(d: &Data, id: ChangesetId) -> Resp<ChangesetInfo> {
    let cs = d
        .changesets
        .get(&id)
        .map(|cs| {
            let mut cs = cs.clone();
            if d.reword_new_reads
                .as_ref()
                .is_some_and(|known| !known.contains(&id))
            {
                cs.message.push_str(" (not what was made)");
            }
            cs
        })
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?
        .clone();
    Ok(Json(ChangesetInfo {
        id,
        generation: generation(d, id),
        root_tree: root_tree(d, id),
        changeset: cs,
        path_at: None,
        renamed: None,
        created_by: None,
    }))
}

/// File-level three-way rebase: the same answers as the real server for
/// whole-file changes, with markers whenever both sides edited a path.
async fn rebase(State(s): State<Shared>, Json(r): Json<RebaseRequest>) -> Resp<RebaseResponse> {
    let mut d = s.lock().unwrap();
    d.rebases.push((r.changeset, r.onto));
    if d.fail_rebase {
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "rebase failed"));
    }
    let orig = d
        .changesets
        .get(&r.changeset)
        .cloned()
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?;
    if orig.parents.first() == Some(&r.onto) {
        return Ok(Json(RebaseResponse::Rebased { id: r.changeset }));
    }
    let ours_files = d
        .files
        .get(&r.onto)
        .cloned()
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?;
    let base_files = orig
        .parents
        .first()
        .map(|p| d.files[p].clone())
        .unwrap_or_default();
    let mut conflicts = vec![];
    let mut clean = BTreeMap::new();
    for (path, ch) in &orig.changes {
        let key = path.to_string();
        let (b, o) = (base_files.get(&key), ours_files.get(&key));
        let same = |a: Option<&FileInfo>, b: Option<&FileInfo>| {
            a.map(|f| (f.content, f.kind)) == b.map(|f| (f.content, f.kind))
        };
        let theirs = match ch {
            FileChange::Modify {
                content,
                kind,
                size,
            } => Some(FileInfo {
                path: path.clone(),
                content: *content,
                kind: *kind,
                size: *size,
            }),
            FileChange::Delete => None,
        };
        if same(theirs.as_ref(), o) {
            continue;
        }
        if same(b, o) {
            clean.insert(path.clone(), ch.clone());
            continue;
        }
        let ours = o.cloned();
        let merged = d.markers(&ours, &theirs);
        conflicts.push(Conflict {
            path: path.clone(),
            base: b.cloned(),
            ours,
            theirs,
            merged_with_markers: merged,
            renamed: None,
            rename_unsearched: false,
        });
    }
    if !conflicts.is_empty() {
        let theirs_files = d.files[&r.changeset].clone();
        name_renames(
            &mut conflicts,
            &base_files,
            &ours_files,
            &theirs_files,
            d.renames_similar,
        );
        return Ok(Json(RebaseResponse::Conflicts { conflicts, clean }));
    }
    let mut extra = orig.extra.clone();
    extra.insert(
        leep_core::changeset::EXTRA_REBASED_FROM.into(),
        r.changeset.to_string(),
    );
    let mut copy = Changeset {
        parents: vec![r.onto],
        changes: clean,
        extra,
        ..orig
    };
    if let Some(tamper) = d.copy_tamper {
        tamper(&mut copy);
    }
    let id = d.insert(copy);
    Ok(Json(RebaseResponse::Rebased { id }))
}

/// Name where a deleted file went, as the real server does for an exact
/// move (ADR 0147): the first file in path order that the deleting side
/// added with the base's content and kind.
fn name_renames(
    conflicts: &mut [Conflict],
    base: &BTreeMap<String, FileInfo>,
    ours: &BTreeMap<String, FileInfo>,
    theirs: &BTreeMap<String, FileInfo>,
    similar: bool,
) {
    for c in conflicts.iter_mut().filter(|c| c.deletes_against_change()) {
        let side = if c.ours.is_none() { ours } else { theirs };
        let Some(b) = c.base.as_ref() else {
            continue;
        };
        let mut hits = side
            .iter()
            .filter(|(p, f)| !base.contains_key(*p) && f.content == b.content && f.kind == b.kind)
            .map(|(p, _)| p);
        if let Some(to) = hits.next() {
            c.renamed = Some(leep_core::api::ConflictRename {
                to: RepoPath::new(to.as_str()).unwrap(),
                similarity: if similar { 90 } else { 100 },
                exact: !similar,
                also: hits.count() as u32,
            });
        }
    }
}

/// File-level three-way merge with the nearest common ancestor as the base:
/// a path both sides changed differently conflicts, with markers when both
/// are text. `clean` is relative to the first parent, like the real server's.
async fn merge(State(s): State<Shared>, Json(r): Json<MergeRequest>) -> Resp<MergeResponse> {
    let mut d = s.lock().unwrap();
    if let Some(hook) = d.on_merge.take() {
        hook(&mut d);
    }
    d.merges.push(r.clone());
    let [ours_id, theirs_id] = r.parents;
    for id in r.parents {
        if !d.changesets.contains_key(&id) {
            return Err(err(StatusCode::NOT_FOUND, "no such changeset"));
        }
    }
    let theirs_anc = ancestors(&d, theirs_id);
    let fork = ancestors(&d, ours_id)
        .into_iter()
        .find(|c| theirs_anc.contains(c));
    let base_files = fork.map(|f| d.files[&f].clone()).unwrap_or_default();
    let ours_files = d.files[&ours_id].clone();
    let theirs_files = d.files[&theirs_id].clone();
    let same = |a: Option<&FileInfo>, b: Option<&FileInfo>| {
        a.map(|f| (f.content, f.kind)) == b.map(|f| (f.content, f.kind))
    };
    let mut conflicts = vec![];
    let mut clean = BTreeMap::new();
    for path in base_files
        .keys()
        .chain(theirs_files.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        let (b, o, t) = (
            base_files.get(path),
            ours_files.get(path),
            theirs_files.get(path),
        );
        if same(t, b) || same(t, o) {
            continue;
        }
        let rp = RepoPath::new(path.as_str()).unwrap();
        if same(b, o) {
            clean.insert(
                rp,
                match t {
                    Some(f) => FileChange::Modify {
                        content: f.content,
                        kind: f.kind,
                        size: f.size,
                    },
                    None => FileChange::Delete,
                },
            );
            continue;
        }
        let (ours, theirs) = (o.cloned(), t.cloned());
        let merged = d.markers(&ours, &theirs);
        conflicts.push(Conflict {
            path: rp,
            base: b.cloned(),
            ours,
            theirs,
            merged_with_markers: merged,
            renamed: None,
            rename_unsearched: false,
        });
    }
    if !conflicts.is_empty() {
        name_renames(
            &mut conflicts,
            &base_files,
            &ours_files,
            &theirs_files,
            d.renames_similar,
        );
        if d.omit_merge_clean {
            clean.clear();
        }
        return Ok(Json(MergeResponse::Conflicts { conflicts, clean }));
    }
    let mut made = Changeset {
        parents: vec![ours_id, theirs_id],
        author: r.authorship.author,
        timestamp: r.authorship.timestamp.unwrap_or(0),
        message: r.message,
        changes: clean,
        extra: r.extra,
    };
    if let Some(tamper) = d.merge_tamper {
        tamper(&mut made);
    }
    let id = d.insert(made);
    Ok(Json(MergeResponse::Merged { id }))
}

/// [`land_once`], with land ids and lost answers when the test asks.
async fn land(State(s): State<Shared>, Json(r): Json<LandRequest>) -> Resp<serde_json::Value> {
    if let Some(v) = s.lock().unwrap().land_fixed.clone() {
        return Ok(Json(v));
    }
    let key = serde_json::to_string(&(&r.target_ref, &r.land_id)).unwrap();
    let known = {
        let d = s.lock().unwrap();
        d.land_answers.get(&key).cloned()
    };
    let resp = match known {
        Some(resp) => Json(resp),
        None => land_once(State(s.clone()), Json(r)).await?,
    };
    let mut d = s.lock().unwrap();
    if d.land_ids {
        d.land_answers.insert(key, resp.0.clone());
    }
    if d.lose_land_answers > 0 {
        d.lose_land_answers -= 1;
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, "killed"));
    }
    let mut v = serde_json::to_value(&resp.0).unwrap();
    if let (LandResponse::Landed { .. }, Some(serde_json::Value::Object(extra))) =
        (&resp.0, &d.land_extra)
    {
        for (k, x) in extra {
            v[k] = x.clone();
        }
    }
    Ok(Json(v))
}

/// Fast-forward when possible; otherwise replay the changes on the head,
/// reporting a conflict when both sides touched the same path differently.
async fn land_once(State(s): State<Shared>, Json(r): Json<LandRequest>) -> Resp<LandResponse> {
    let mut d = s.lock().unwrap();
    land_in(&mut d, r, None)
}

/// `POST /v1/land/check`: the land's answer for the body, with its squash
/// in place of a stored changeset, and nothing inserted or moved. A land
/// id already answered gets that answer, as the land would give it.
async fn land_check(
    State(s): State<Shared>,
    Json(r): Json<LandCheckRequest>,
) -> Resp<serde_json::Value> {
    let delay = s.lock().unwrap().land_check_delay;
    if let Some(t) = delay {
        tokio::time::sleep(t).await;
    }
    let mut d = s.lock().unwrap();
    d.land_checks.push(r.clone());
    if !d.land_check {
        return Err(err(StatusCode::NOT_FOUND, "no such route"));
    }
    if let Some(status) = d.land_check_fail {
        return Err(err(status, "check failed"));
    }
    if let Some(sq) = &r.squash {
        if sq.changeset.id() != r.land.changeset {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "the squash is not the changeset",
            ));
        }
        if d.squash_claims == Some(false) {
            let why = format!("squash_of={}: the squash would hold too much", sq.tip);
            return Err(err(StatusCode::BAD_REQUEST, &why));
        }
    }
    let key = serde_json::to_string(&(&r.land.target_ref, &r.land.land_id)).unwrap();
    let squash = r.squash.map(|s| s.changeset);
    let resp = match d.land_answers.get(&key).cloned() {
        Some(resp) if r.land.land_id.is_some() => Json(resp),
        _ => match land_in(&mut d, r.land.clone(), Some(squash.clone())) {
            // Asked, and refused for review: the conflicts first, if any.
            Err((status, Json(e)))
                if r.conflicts_first
                    && d.land_check_first
                    && e.code.as_deref() == Some(error_code::NEEDS_REVIEW) =>
            {
                let target = r.land.target_ref.clone();
                let had = d.require_review.remove(&target);
                let again = land_in(&mut d, r.land, Some(squash));
                if had {
                    d.require_review.insert(target);
                }
                return match again {
                    Ok(Json(c @ LandResponse::Conflicts { .. })) => {
                        let mut v = serde_json::to_value(&c).unwrap();
                        v["refused"] = serde_json::json!({ "code": e.code, "error": e.error });
                        Ok(Json(v))
                    }
                    _ => Err((status, Json(e))),
                };
            }
            other => other?,
        },
    };
    let mut v = serde_json::to_value(&resp.0).unwrap();
    if let (LandResponse::Landed { .. }, Some(serde_json::Value::Object(extra))) =
        (&resp.0, &d.land_extra)
    {
        for (k, x) in extra {
            v[k] = x.clone();
        }
    }
    if matches!(resp.0, LandResponse::Landed { .. }) {
        v["attempts"] = 0.into();
    }
    Ok(Json(v))
}

/// The land, or with `check` (and the unstored squash it may carry) what
/// it would answer, changing nothing.
fn land_in(d: &mut Data, r: LandRequest, check: Option<Option<Changeset>>) -> Resp<LandResponse> {
    let dry = check.is_some();
    let cs = match check.flatten() {
        Some(cs) => cs,
        None => d
            .changesets
            .get(&r.changeset)
            .cloned()
            .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?,
    };
    if d.require_signed.contains(&r.target_ref)
        && !d.signatures.iter().any(|(c, _)| *c == r.changeset)
    {
        if d.codes {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(
                    ErrorResponse::new(format!("changeset {} lacks a signature", r.changeset))
                        .with_code(error_code::NOT_SIGNED),
                ),
            ));
        }
        return Err(err(
            StatusCode::BAD_REQUEST,
            &format!("changeset {} is not signed by a trusted key", r.changeset),
        ));
    }
    let approved = d
        .reviews
        .iter()
        .rev()
        .find(|(c, _)| *c == r.changeset)
        .is_some_and(|(_, v)| *v == leep_core::review::Verdict::Approve);
    let origins = cs
        .extra
        .get(leep_core::changeset::EXTRA_REBASED_FROM)
        .map_or(0, |ids| ids.split(',').count());
    if d.require_review.contains(&r.target_ref) && d.max_origins.is_some_and(|max| origins > max) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(
                ErrorResponse::new(format!("changeset {} names too many origins", r.changeset))
                    .with_code(error_code::INVALID),
            ),
        ));
    }
    if d.require_review.contains(&r.target_ref) && !approved {
        let path = cs
            .changes
            .keys()
            .next()
            .map(|p| p.to_string())
            .unwrap_or_default();
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(
                ErrorResponse::new(format!(
                    "changeset {} {}: path {path} needs approval from one of [{}]",
                    r.changeset,
                    leep_core::review::NEEDS_REVIEW_MARKER,
                    d.review_owners.0.join(", ")
                ))
                .with_code(error_code::NEEDS_REVIEW),
            ),
        ));
    }
    let head = d.refs.get(&r.target_ref).copied();
    if head.is_none() && r.create == Some(false) {
        return Err(err(
            StatusCode::NOT_FOUND,
            &format!(
                "not found: ref {:?} {}",
                r.target_ref,
                leep_core::refname::MISSING_REF_MARKER
            ),
        ));
    }
    let parent = cs.parents.first().copied();
    // A head the changeset already has in its history (its parent, or
    // further down a stack) is fast-forwarded, as the server does.
    let Some(head) = head.filter(|h| Some(*h) != parent && !d.has_ancestor(&cs, h)) else {
        let msg = format!("landed {}", r.changeset);
        if !dry {
            d.set_ref(&r.target_ref, Some(r.changeset), "land", Some(msg));
        }
        return Ok(Json(LandResponse::Landed {
            landed: r.changeset,
            rebased: false,
            attempts: 1,
        }));
    };
    let base_files = parent.map(|p| d.files[&p].clone()).unwrap_or_default();
    let head_files = d.files[&head].clone();
    let mut conflicts = vec![];
    let mut clean = std::collections::BTreeMap::new();
    for (path, ch) in &cs.changes {
        let key = path.to_string();
        let (b, h) = (base_files.get(&key), head_files.get(&key));
        if b.map(|f| f.content) == h.map(|f| f.content) {
            clean.insert(path.clone(), ch.clone());
            continue;
        }
        let theirs = match ch {
            FileChange::Modify {
                content,
                kind,
                size,
            } => Some(FileInfo {
                path: path.clone(),
                content: *content,
                kind: *kind,
                size: *size,
            }),
            FileChange::Delete => None,
        };
        if theirs.as_ref().map(|f| f.content) == h.map(|f| f.content) {
            continue;
        }
        let ours = h.cloned();
        let merged = d.markers3(&b.cloned(), &ours, &theirs);
        conflicts.push(Conflict {
            path: path.clone(),
            base: b.cloned(),
            ours,
            theirs,
            merged_with_markers: merged,
            renamed: None,
            rename_unsearched: false,
        });
    }
    if !conflicts.is_empty() {
        let theirs_files = d.files.get(&r.changeset).cloned().unwrap_or_default();
        name_renames(
            &mut conflicts,
            &base_files,
            &head_files,
            &theirs_files,
            d.renames_similar,
        );
        return Ok(Json(LandResponse::Conflicts {
            onto: head,
            conflicts,
            clean,
        }));
    }
    let mut rebased = cs;
    rebased.parents = vec![head];
    if dry {
        return Ok(Json(LandResponse::Landed {
            landed: rebased.id(),
            rebased: true,
            attempts: 0,
        }));
    }
    let id = d.insert(rebased);
    let msg = format!("landed {}", r.changeset);
    d.set_ref(&r.target_ref, Some(id), "land", Some(msg));
    Ok(Json(LandResponse::Landed {
        landed: id,
        rebased: true,
        attempts: 1,
    }))
}

fn pairs(raw: &Option<String>) -> Vec<(String, String)> {
    let raw = raw.as_deref().unwrap_or("");
    let mut out = Vec::new();
    for kv in raw.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        // Enough decoding for the `:` and `/` the client escapes.
        let v = v.replace("%3A", ":").replace("%3a", ":");
        out.push((k.to_string(), v.replace("%2F", "/").replace("%2f", "/")));
    }
    out
}

fn record(d: &mut Data, path: &str, raw: &Option<String>) {
    d.queries
        .push((path.to_string(), raw.clone().unwrap_or_default()));
}

/// Generations of `from` and all its ancestors, without recursion.
fn generations(d: &Data, from: ChangesetId) -> HashMap<ChangesetId, u64> {
    let mut gen: HashMap<ChangesetId, u64> = HashMap::new();
    let mut stack = vec![from];
    while let Some(&c) = stack.last() {
        if gen.contains_key(&c) {
            stack.pop();
            continue;
        }
        let parents = &d.changesets[&c].parents;
        let todo: Vec<ChangesetId> = parents
            .iter()
            .filter(|p| !gen.contains_key(*p))
            .copied()
            .collect();
        if todo.is_empty() {
            let g = parents.iter().map(|p| gen[p]).max().unwrap_or(0) + 1;
            gen.insert(c, g);
            stack.pop();
        } else {
            stack.extend(todo);
        }
    }
    gen
}

/// Every ancestor, newest first by generation then id, honoring repeated
/// `extra` (`k:v` or `k`) and `author`, like the real server.
async fn log(
    State(s): State<Shared>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    let (delay, full) = {
        let d = s.lock().unwrap();
        (d.log_delay, d.full_log_delay)
    };
    let summary = raw.as_deref().is_some_and(|q| q.contains("fields=summary"));
    if let Some(t) = delay.or(full.filter(|_| !summary)) {
        tokio::time::sleep(t).await;
    }
    let mut d = s.lock().unwrap();
    d.log_heads.push(id.clone());
    if let Some(status) = d.log_status {
        record(&mut d, "log", &raw);
        return status_answer(status);
    }
    match head_of(&d, &id) {
        Ok((id, resolved)) => {
            record(&mut d, "log", &raw);
            with_resolved(log_of(&d, id, &raw), id, resolved)
        }
        Err(e) => {
            use axum::response::IntoResponse;
            e.into_response()
        }
    }
}

fn log_of(d: &Data, id: ChangesetId, raw: &Option<String>) -> Resp<LogResponse> {
    if !d.changesets.contains_key(&id) {
        return Err(err(StatusCode::NOT_FOUND, "no such changeset"));
    }
    let gen = generations(d, id);
    let mut order: Vec<(u64, ChangesetId)> = gen.iter().map(|(c, g)| (*g, *c)).collect();
    order.sort_unstable_by(|a, b| b.cmp(a));
    let q = pairs(raw);
    let following = q.iter().any(|(k, v)| k == "follow" && v == "true");
    let mut entries = Vec::new();
    for (generation, c) in order {
        let cs = d.changesets[&c].clone();
        let ok = q.iter().all(|(k, v)| match k.as_str() {
            "author" => cs.author.to_lowercase().contains(&v.to_lowercase()),
            // As the server's path history: changesets that change it.
            "path" if !following => cs.changes.keys().any(|p| p.is_within(v)),
            "extra" => match v.split_once(':') {
                Some((k, want)) => cs.extra.get(k).is_some_and(|h| h == want),
                None => cs.extra.contains_key(v),
            },
            _ => true,
        });
        if ok {
            let follow = q.iter().any(|(k, v)| k == "follow" && v == "true");
            entries.push(ChangesetInfo {
                id: c,
                generation,
                root_tree: root_tree(d, c),
                changeset: cs,
                path_at: follow
                    .then(|| q.iter().find(|(k, _)| k == "path"))
                    .flatten()
                    .and_then(|(_, p)| RepoPath::new(p.as_str()).ok()),
                renamed: None,
                created_by: None,
            });
        }
    }
    let limit = q
        .iter()
        .find(|(k, _)| k == "limit")
        .map_or(100, |(_, v)| v.parse().unwrap());
    let after = q
        .iter()
        .find(|(k, _)| k == "after")
        .map(|(_, v)| v.as_str());
    let (entries, next) = page(d, entries, limit, after);
    Ok(Json(LogResponse {
        entries,
        next,
        answered_at: None,
        behind: None,
    }))
}

/// File-level diff between two changesets, with rename detection when asked,
/// like the real server (`renames=true`, `rename_threshold`).
async fn diff(State(s): State<Shared>, RawQuery(raw): RawQuery) -> Resp<DiffResponse> {
    let hang = {
        let mut d = s.lock().unwrap();
        if d.diff_hang {
            record(&mut d, "diff", &raw);
        }
        d.diff_hang
    };
    if hang {
        // Longer than any test; the client's limit ends it.
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        return Err(err(StatusCode::GATEWAY_TIMEOUT, "held"));
    }
    let mut d = s.lock().unwrap();
    record(&mut d, "diff", &raw);
    if let Some(status) = d.diff_status {
        return Err(status_err(status));
    }
    let q: HashMap<String, String> = pairs(&raw).into_iter().collect();
    let id = |k: &str| -> Result<Option<ChangesetId>, ()> {
        q.get(k).map(|v| v.parse().map_err(|_| ())).transpose()
    };
    let bad_id = |()| err(StatusCode::BAD_REQUEST, "bad id");
    let from = id("from").map_err(bad_id)?;
    let to = id("to")
        .map_err(bad_id)?
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "missing to"))?;
    let none = BTreeMap::new();
    let old = match from {
        None => &none,
        Some(f) => d
            .files
            .get(&f)
            .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?,
    };
    let prefix = q.get("prefix").map_or("", String::as_str);
    let new = d
        .files
        .get(&to)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?;
    let mut entries = Vec::new();
    for path in old
        .keys()
        .chain(new.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if !RepoPath::new(path.as_str()).unwrap().is_within(prefix) {
            continue;
        }
        let (o, n) = (old.get(path), new.get(path));
        // As the real tree diff: any field of the entry, size included.
        if o.map(|f| (f.content, f.kind, f.size)) != n.map(|f| (f.content, f.kind, f.size)) {
            entries.push(DiffEntry {
                path: RepoPath::new(path.as_str()).unwrap(),
                old: o.cloned(),
                new: n.cloned(),
            });
        }
    }
    if d.diff_drop {
        entries.pop();
    }
    if let Some(p) = &d.diff_wrong_entry_path {
        if let Some(e) = entries.first_mut() {
            e.path = RepoPath::new(p.as_str()).unwrap();
        }
    }
    if let Some(p) = &d.diff_drop_path {
        entries.retain(|e| e.path.as_str() != p);
    }
    if d.diff_extra {
        let content = Hash::of_blob(b"diff_extra");
        entries.push(DiffEntry {
            path: RepoPath::new("zzz-not-in-any-changeset").unwrap(),
            old: None,
            new: Some(FileInfo {
                path: RepoPath::new("zzz-not-in-any-changeset").unwrap(),
                content,
                kind: FileKind::Regular,
                size: 10,
            }),
        });
    }
    let mut resp = DiffResponse {
        entries,
        ..Default::default()
    };
    if q.get("renames").is_some_and(|v| v == "true") {
        let mut opts = leep_core::rename::RenameOptions::default();
        if let Some(t) = q.get("rename_threshold") {
            opts.threshold = t
                .parse()
                .map_err(|_| err(StatusCode::BAD_REQUEST, "bad rename_threshold"))?;
        }
        let (deleted, added) = leep_core::rename::split_entries(&resp.entries);
        let found =
            leep_core::rename::detect_renames(deleted, added, opts, |h| d.blobs.get(h).cloned());
        resp.renames = found.renames;
        resp.renames_truncated = found.truncated;
    }
    // Like the server: page the entries, each rename on its `to` entry's page.
    if let Some(e) = long_path_refusal(&d, &q) {
        return Err(e);
    }
    let (entries, next) = path_page(&d, std::mem::take(&mut resp.entries), &q);
    resp.renames
        .retain(|r| entries.iter().any(|e| e.path == r.to));
    resp.entries = entries;
    resp.next = next;
    if d.diff_next && resp.next.is_none() {
        resp.next = Some("zzzz".into());
    }
    Ok(Json(resp))
}

/// Answers with the requested changeset itself, which is all the CLI tests
/// need to see the client build the request and decode the response.
async fn last_change(
    State(s): State<Shared>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Resp<LastChangeResponse> {
    let mut d = s.lock().unwrap();
    record(&mut d, "last-change", &raw);
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    let cs = d
        .changesets
        .get(&id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?
        .clone();
    let path = pairs(&raw)
        .into_iter()
        .find(|(k, _)| k == "path")
        .map(|(_, v)| v.replace("%2F", "/"))
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "missing path"))?;
    // As the server: a path with no file at or below it never existed.
    let exists = d
        .files
        .get(&id)
        .is_some_and(|all| all.values().any(|f| f.path.is_within(&path)));
    if !exists {
        return Err(err(
            StatusCode::NOT_FOUND,
            &format!("path {path:?} at {id}"),
        ));
    }
    Ok(Json(LastChangeResponse {
        path,
        changeset: ChangesetInfo {
            id,
            generation: 0,
            root_tree: root_tree(&d, id),
            changeset: cs,
            path_at: None,
            renamed: None,
            created_by: None,
        },
        concurrent: vec![],
        answered_at: None,
        behind: None,
    }))
}

/// One summary per line owner; every line is attributed to the requested
/// changeset, which is all the CLI tests need. A blame of `cut.txt` says it
/// stopped at a version past the limits.
async fn blame(
    State(s): State<Shared>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    Query(q): Query<HashMap<String, String>>,
) -> Resp<BlameResponse> {
    let mut d = s.lock().unwrap();
    record(&mut d, "blame", &raw);
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    if d.blame_checks_paths {
        let path = q.get("path").map(String::as_str).unwrap_or("");
        let has = d
            .files
            .get(&id)
            .is_some_and(|all| all.values().any(|f| f.path.as_str() == path));
        if !has {
            return Err(err(
                StatusCode::NOT_FOUND,
                &format!("not found: file {path} at {id}"),
            ));
        }
    }
    let cs = d
        .changesets
        .get(&id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?;
    let summary = ChangesetSummary {
        author: cs.author.clone(),
        timestamp: cs.timestamp,
        message_first_line: cs.message.lines().next().unwrap_or("").into(),
        agent: cs
            .extra
            .iter()
            .filter(|(k, _)| k.starts_with("agent."))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    };
    Ok(Json(BlameResponse {
        path: RepoPath::new("a.txt").unwrap(),
        lines: d
            .blame_lines
            .clone()
            .unwrap_or_else(|| vec!["hello".into()])
            .into_iter()
            .enumerate()
            .map(|(i, text)| BlameLine {
                changeset: id,
                origin_line: i as u32 + 1,
                text,
            })
            .collect(),
        changesets: BTreeMap::from([(id, summary)]),
        answered_at: None,
        behind: None,
        cut: raw
            .as_deref()
            .is_some_and(|q| q.contains("path=cut.txt"))
            .then(|| leep_core::api::BlameCut {
                reason: leep_core::api::BlameCut::TOO_LARGE.into(),
                at: vec![id],
            }),
    }))
}

/// Counts first-parent changesets by author; just enough to see the client
/// decode the response.
/// Literal substring search over a revision's text files: just enough to
/// check what the client asks for and how it decodes the answer.
async fn search(
    State(s): State<Shared>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Resp<SearchResponse> {
    let mut d = s.lock().unwrap();
    record(&mut d, "search", &raw);
    let id: ChangesetId = id
        .parse()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?;
    let q: HashMap<String, String> = pairs(&raw).into_iter().collect();
    let needle = q.get("q").cloned().unwrap_or_default();
    let ci = q.get("i").is_some_and(|v| v == "true");
    let limit: usize = q.get("limit").map_or(100, |l| l.parse().unwrap());
    let prefix = q.get("path").cloned().unwrap_or_default();
    let files = d
        .files
        .get(&id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such changeset"))?;
    let mut matches = Vec::new();
    for (path, f) in files {
        if !f.path.is_within(&prefix) {
            continue;
        }
        let text = String::from_utf8_lossy(&d.blobs[&f.content]).into_owned();
        for (i, line) in text.lines().enumerate() {
            let hit = if ci {
                line.to_lowercase().find(&needle.to_lowercase())
            } else {
                line.find(&needle)
            };
            if let Some(start) = hit {
                matches.push(SearchMatch {
                    path: RepoPath::new(path.as_str()).unwrap(),
                    line_number: i as u64 + 1,
                    line: line.to_string(),
                    ranges: vec![SearchRange {
                        start: start as u32,
                        end: (start + needle.len()) as u32,
                    }],
                });
            }
        }
    }
    let total = matches.len();
    let offset: usize = q.get("after").map_or(0, |a| a.parse().unwrap());
    let (matches, next) = page(&d, matches, limit, q.get("after").map(String::as_str));
    Ok(Json(SearchResponse {
        truncated: total > offset + matches.len(),
        matches,
        stats: SearchStats::default(),
        next,
        answered_at: None,
        behind: None,
    }))
}

async fn provenance(
    State(s): State<Shared>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Resp<ProvenanceResponse> {
    let mut d = s.lock().unwrap();
    record(&mut d, "provenance", &raw);
    let mut cur: Option<ChangesetId> = Some(
        id.parse()
            .map_err(|_| err(StatusCode::BAD_REQUEST, "bad id"))?,
    );
    let mut by_author: BTreeMap<String, u64> = BTreeMap::new();
    let mut scanned = 0;
    let path = pairs(&raw).into_iter().find(|(k, _)| k == "path");
    while let Some(c) = cur {
        let cs = &d.changesets[&c];
        // As the server: only the changesets that touch `path`.
        if path
            .as_ref()
            .is_none_or(|(_, p)| cs.changes.keys().any(|k| k.is_within(p)))
        {
            *by_author.entry(cs.author.clone()).or_default() += 1;
        }
        scanned += 1;
        cur = cs.parents.first().copied();
    }
    Ok(Json(ProvenanceResponse {
        agents: vec![],
        humans: by_author
            .into_iter()
            .map(|(author, changesets)| HumanStat {
                author,
                changesets,
                files_touched: 0,
                first: 0,
                last: 0,
            })
            .collect(),
        scanned,
        truncated: false,
    }))
}

async fn list_review_requests(
    State(s): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<ReviewRequestsResponse> {
    let d = s.lock().unwrap();
    let requests = d
        .review_requests
        .iter()
        .filter(|e| {
            q.get("changeset")
                .is_none_or(|c| *c == e.request.changeset.to_string())
        })
        .cloned()
        .collect();
    Json(ReviewRequestsResponse {
        me: None,
        requests,
        next: None,
    })
}

async fn get_review_request(
    State(s): State<Shared>,
    Path(id): Path<u64>,
) -> Resp<ReviewRequestEntry> {
    let d = s.lock().unwrap();
    d.review_requests
        .iter()
        .find(|e| e.request.id == id)
        .cloned()
        .map(Json)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such review request"))
}

/// A note as the server would answer it; only what the CLI shows matters.
fn note_entry(id: u64, req: &AddNoteRequest) -> NoteEntry {
    NoteEntry {
        id,
        kind: req.kind.clone(),
        trust: "agent".into(),
        endorsed_by: None,
        endorsed_at: None,
        endorsed: false,
        stale: None,
        state: "open".into(),
        principal: "ada".into(),
        anchor_type: req.anchor.kind.clone(),
        at: req.at.as_deref().and_then(|a| a.parse().ok()),
        lines: req.lines,
        session: None,
        created: 1,
        expires: None,
        superseded_by: None,
        reported_by: None,
        bytes: (req.title.len() + req.body.len()) as u64,
        untrusted: NoteText {
            title: req.title.clone(),
            body: req.body.clone(),
            anchor: req.anchor.value.clone(),
            agent_model: req.agent_model.clone(),
        },
        repeat: false,
    }
}

/// Like the real server, takes only a full id as a changeset anchor.
async fn add_note(
    State(s): State<Shared>,
    Json(req): Json<AddNoteRequest>,
) -> Result<Json<NoteEntry>, axum::response::Response> {
    use axum::response::IntoResponse;
    if req.anchor.kind == "changeset"
        && !(req.anchor.value.len() == 64 && req.anchor.value.parse::<ChangesetId>().is_ok())
    {
        let msg = format!("revision {:?}", req.anchor.value);
        return Err(err(StatusCode::NOT_FOUND, &msg).into_response());
    }
    let mut d = s.lock().unwrap();
    if let Some(code) = d.refuse_notes {
        return Err(refusal(&d, code));
    }
    if d.repeat_notes && req.supersedes.is_none() {
        if let Some(i) = d.notes.iter().position(|n| *n == req) {
            return Ok(Json(NoteEntry {
                repeat: true,
                ..note_entry(i as u64 + 1, &req)
            }));
        }
    }
    d.notes.push(req.clone());
    Ok(Json(note_entry(d.notes.len() as u64, &req)))
}

async fn list_notes(
    State(s): State<Shared>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Resp<NotesResponse> {
    // Counted on arrival, so a request the client gave up on still shows.
    let delay = {
        let mut d = s.lock().unwrap();
        d.note_query_pairs.push(pairs.clone());
        d.notes_delay
    };
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    let mut d = s.lock().unwrap();
    let paths: Vec<String> = pairs
        .iter()
        .filter(|(k, _)| k == "path")
        .map(|(_, v)| v.clone())
        .collect();
    if d.notes_one_path && paths.len() > 1 {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "Failed to deserialize query string: duplicate field `path`",
        ));
    }
    let q: HashMap<String, String> = pairs.into_iter().collect();
    d.note_queries.push(q.clone());
    if d.notes_refs_only
        && q.get("ref")
            .is_some_and(|r| r.parse::<ChangesetId>().is_ok())
    {
        let msg = format!("ref {:?}", q["ref"]);
        return Err(err(StatusCode::NOT_FOUND, &msg));
    }
    let notes = d
        .notes
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            q.get("changeset")
                .is_none_or(|c| n.anchor.kind == "changeset" && *c == n.anchor.value)
        })
        // On a path or a directory above it, as the server matches.
        .filter(|(_, n)| {
            paths.is_empty()
                || n.anchor.kind == "path"
                    && paths.iter().any(|p| {
                        *p == n.anchor.value || p.starts_with(&format!("{}/", n.anchor.value))
                    })
        })
        .map(|(i, n)| {
            let mut e = note_entry(i as u64 + 1, n);
            if let Some(stale) = q.get("ref").and_then(|r| d.notes_stale_at.get(r)) {
                e.stale = Some(stale.contains(&e.id));
            }
            e
        })
        .collect();
    Ok(Json(NotesResponse { notes, next: None }))
}

/// A gateway in front of the server, as hosted servers have: its own pages,
/// without Leep's headers.
#[derive(Clone, Debug)]
pub enum Gateway {
    /// Answer every request with this page, as while the server is stopped
    /// (502, 503, 530) or as a login page (200).
    Page(GatewayPage),
    /// Answer `GET /v1/blobs/{hash}` with this page and pass the rest on,
    /// as a proxy that routes only some paths.
    BlobsPage(GatewayPage),
    /// Answer `POST /v1/blobs/missing` with this page and pass the rest on.
    MissingPage(GatewayPage),
    /// Pass requests on; carry out the next `POST /v1/land` but answer it
    /// with this page, and every request after it (the server stopped
    /// right after the land).
    CutLand(GatewayPage),
    /// Pass requests on; carry out the next `POST /v1/land` and send its
    /// answer, but cut the connection after half of the body.
    CutLandBody,
    /// Pass every request on but `GET /v1/ready`, which gets this page: a
    /// proxy that does not route the path.
    ReadyNotRouted(GatewayPage),
    /// Answer `POST /v1/rebase` with this page and pass the rest on, as a
    /// proxy that routes only some paths.
    RebasePage(GatewayPage),
    /// Pass every request on but `POST /v1/land`, which gets this page and
    /// is not carried out: a gateway whose rule for writes refuses it.
    LandPage(GatewayPage),
    /// Carry out the next `POST /v1/land` but answer it with the first
    /// page (its answer lost), then answer every later land with the
    /// second, not carried out; pass every other request on.
    LandThen(GatewayPage, GatewayPage),
    /// Answer every request but a `GET` with this page, not passed on, and
    /// pass reads on: a gateway whose rule for writes refuses them.
    WritePage(GatewayPage),
}

#[derive(Clone, Debug)]
pub struct GatewayPage {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
    /// Echo the request's `X-Request-Id`, as some proxies do.
    pub echo_request_id: bool,
    /// A `Location` header, for a redirect.
    pub location: Option<&'static str>,
}

impl GatewayPage {
    /// An HTML error page like a CDN's, long enough that printing it whole
    /// would bury the message.
    pub fn html(status: u16) -> GatewayPage {
        let filler = "<p>Please try again in a few minutes.</p>\n".repeat(80);
        GatewayPage {
            status,
            content_type: "text/html; charset=UTF-8",
            echo_request_id: false,
            location: None,
            body: format!(
                "<!DOCTYPE html>\n<html><head><title>{status} | gateway</title></head>\n\
                 <body><h1>Error {status}</h1>\n{filler}</body></html>\n"
            ),
        }
    }

    /// A gateway's own JSON, such as `{"message":"Service Unavailable"}`.
    pub fn json(status: u16, body: &str) -> GatewayPage {
        GatewayPage {
            status,
            content_type: "application/json",
            body: body.to_string(),
            echo_request_id: false,
            location: None,
        }
    }

    /// A redirect to the login page at [`LOGIN_PATH`] on the same address,
    /// which the mock answers with [`GatewayPage::login`] while a gateway
    /// is set.
    pub fn login_redirect() -> GatewayPage {
        GatewayPage {
            status: 302,
            content_type: "text/html",
            body: String::new(),
            echo_request_id: false,
            location: Some(LOGIN_PATH),
        }
    }

    /// This page with the request's id echoed.
    pub fn echoing(mut self) -> GatewayPage {
        self.echo_request_id = true;
        self
    }

    /// A login page, answered with 200 as after a followed redirect.
    pub fn login() -> GatewayPage {
        GatewayPage {
            status: 200,
            echo_request_id: false,
            location: None,
            content_type: "text/html",
            body: "<!DOCTYPE html><html><body><form action=\"/login\">Sign in</form></body></html>"
                .into(),
        }
    }
}

/// Where [`GatewayPage::login_redirect`] points.
pub const LOGIN_PATH: &str = "/login";

fn gateway_page(
    p: &GatewayPage,
    req_id: Option<axum::http::HeaderValue>,
) -> axum::response::Response {
    let mut resp = axum::response::Response::new(axum::body::Body::from(p.body.clone()));
    *resp.status_mut() = StatusCode::from_u16(p.status).unwrap();
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static(p.content_type),
    );
    if let Some(id) = req_id.filter(|_| p.echo_request_id) {
        resp.headers_mut().insert(REQUEST_ID_HEADER, id);
    }
    if let Some(to) = p.location {
        resp.headers_mut().insert(
            axum::http::header::LOCATION,
            axum::http::HeaderValue::from_static(to),
        );
    }
    resp
}

/// `resp` with only half of its body sent, then the connection dropped, as
/// when an answer is cut on its way.
async fn cut_body(resp: axum::response::Response) -> axum::response::Response {
    let (mut parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    let half = bytes.slice(..bytes.len() / 2);
    // The pause lets the headers and the first half go out before the cut.
    let stream = futures_util::stream::unfold(Some(half), |next| async move {
        match next {
            Some(half) => Some((Ok::<Bytes, std::io::Error>(half), None)),
            None => {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Some((Err(std::io::Error::other("cut")), None))
            }
        }
    });
    axum::response::Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

/// The request's id on every answer, as leep-server has sent it since
/// request ids; what tells a client that an answer is the server's own
/// when no version header does.
async fn echo_request_id(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let id = req.headers().get(REQUEST_ID_HEADER).cloned();
    let mut resp = next.run(req).await;
    if let Some(id) = id {
        resp.headers_mut().entry(REQUEST_ID_HEADER).or_insert(id);
    }
    resp
}

async fn gateway(
    State(s): State<Shared>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let g = s.lock().unwrap().gateway.clone();
    let id = req.headers().get(REQUEST_ID_HEADER).cloned();
    let land = req.method() == axum::http::Method::POST && req.uri().path() == "/v1/land";
    match g {
        None => next.run(req).await,
        Some(_) if req.uri().path() == LOGIN_PATH => gateway_page(&GatewayPage::login(), id),
        Some(Gateway::Page(p)) => gateway_page(&p, id),
        Some(Gateway::BlobsPage(p))
            if req.method() == axum::http::Method::GET
                && req.uri().path().starts_with("/v1/blobs/") =>
        {
            s.lock().unwrap().gateway_blob_pages += 1;
            gateway_page(&p, id)
        }
        Some(Gateway::BlobsPage(_)) => next.run(req).await,
        Some(Gateway::MissingPage(p))
            if req.method() == axum::http::Method::POST
                && req.uri().path() == "/v1/blobs/missing" =>
        {
            gateway_page(&p, id)
        }
        Some(Gateway::MissingPage(_)) => next.run(req).await,
        Some(Gateway::ReadyNotRouted(p)) if req.uri().path() == "/v1/ready" => gateway_page(&p, id),
        Some(Gateway::ReadyNotRouted(_)) => next.run(req).await,
        Some(Gateway::RebasePage(p))
            if req.method() == axum::http::Method::POST && req.uri().path() == "/v1/rebase" =>
        {
            gateway_page(&p, id)
        }
        Some(Gateway::RebasePage(_)) => next.run(req).await,
        Some(Gateway::LandPage(p)) if land => gateway_page(&p, id),
        Some(Gateway::LandPage(_)) => next.run(req).await,
        Some(Gateway::LandThen(first, then)) if land => {
            let _ = next.run(req).await;
            s.lock().unwrap().gateway = Some(Gateway::LandPage(then));
            gateway_page(&first, id)
        }
        Some(Gateway::LandThen(..)) => next.run(req).await,
        Some(Gateway::WritePage(p)) if req.method() != axum::http::Method::GET => {
            gateway_page(&p, id)
        }
        Some(Gateway::WritePage(_)) => next.run(req).await,
        Some(Gateway::CutLand(p)) => {
            let resp = next.run(req).await;
            if !land {
                return resp;
            }
            s.lock().unwrap().gateway = Some(Gateway::Page(p.clone()));
            gateway_page(&p, id)
        }
        Some(Gateway::CutLandBody) => {
            let resp = next.run(req).await;
            if !land {
                return resp;
            }
            s.lock().unwrap().gateway = None;
            cut_body(resp).await
        }
    }
}

/// With `feature_headers`, the version and features on every answer.
async fn feature_headers(
    State(s): State<Shared>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut resp = next.run(req).await;
    let features = {
        let d = s.lock().unwrap();
        d.feature_headers
            .then(|| (!d.features_header_dropped).then(|| header_features(&d)))
    };
    if let Some(f) = features {
        let h = resp.headers_mut();
        h.insert(
            leep_core::version::VERSION_HEADER,
            axum::http::HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
        );
        if let Some(f) = f {
            h.insert(
                leep_core::version::FEATURES_HEADER,
                axum::http::HeaderValue::from_str(&f).unwrap(),
            );
        }
    }
    resp
}

/// 404 unless `batch` or `land_ids` is on, like a server from before
/// `/v1/ready` named features; with one, ready and naming it.
async fn ready(State(s): State<Shared>) -> Resp<ReadyResponse> {
    let delay = s.lock().unwrap().ready_delay;
    if let Some(t) = delay {
        tokio::time::sleep(t).await;
    }
    let mut d = s.lock().unwrap();
    d.ready_calls += 1;
    let features = features_of(&d);
    if features.is_empty() {
        return Err(err(StatusCode::NOT_FOUND, "no such route"));
    }
    Ok(Json(ReadyResponse {
        status: "ready".into(),
        failed: vec![],
        features,
    }))
}

/// As a real server names them: `version-headers` always, as every
/// server that sends the headers has it.
fn header_features(d: &Data) -> String {
    let mut all = vec![leep_core::version::FEATURE_VERSION_HEADERS.to_string()];
    all.extend(features_of(d));
    all.join(",")
}

fn features_of(d: &Data) -> Vec<String> {
    let mut features = Vec::new();
    if d.batch {
        features.push(FEATURE_BLOB_BATCH.to_string());
    }
    if d.batch && d.batch_zstd {
        features.push(FEATURE_BLOB_BATCH_ZSTD.to_string());
    }
    if d.upload_batch {
        features.push(FEATURE_BLOB_UPLOAD_BATCH.to_string());
    }
    if d.submit {
        features.push(leep_core::api::FEATURE_SUBMIT.to_string());
    }
    if d.land_ids {
        features.push(FEATURE_LAND_ID.to_string());
    }
    if d.review_overlaps.is_some() {
        features.push(FEATURE_REVIEW_OVERLAPS.to_string());
    }
    if d.land_check {
        features.push(FEATURE_LAND_CHECK.to_string());
    }
    if d.land_check && d.land_check_first {
        features.push(leep_core::api::FEATURE_LAND_CHECK_CONFLICTS_FIRST.to_string());
    }
    if d.line_log.is_some() {
        features.push(FEATURE_LINE_LOG.to_string());
    }
    features
}

/// `GET /v1/log/{id}/lines`: the canned page the cursor names.
async fn log_lines(State(s): State<Shared>, RawQuery(raw): RawQuery) -> Resp<LineLogResponse> {
    let mut d = s.lock().unwrap();
    record(&mut d, "log_lines", &raw);
    let Some(pages) = d.line_log.clone() else {
        return Err(err(StatusCode::NOT_FOUND, "no such route"));
    };
    let after = raw
        .unwrap_or_default()
        .split('&')
        .find_map(|kv| kv.strip_prefix("after=").map(String::from));
    let k = match after {
        None => 0,
        Some(a) => a
            .strip_prefix('p')
            .and_then(|n| n.parse::<usize>().ok())
            .ok_or_else(|| err(StatusCode::BAD_REQUEST, "bad cursor"))?,
    };
    pages
        .get(k)
        .cloned()
        .map(Json)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "bad cursor"))
}

/// `POST /v1/blobs/batch`: corrupt blobs get garbage, `fail_blobs` are
/// answered (only per-blob GETs fail), at most `batch_cap` blobs.
async fn blob_batch(
    State(s): State<Shared>,
    Json(req): Json<BlobBatchRequest>,
) -> Result<Vec<u8>, (StatusCode, Json<ErrorResponse>)> {
    let hook = s.lock().unwrap().on_first_blob.take();
    if let Some(f) = hook {
        f();
    }
    let mut d = s.lock().unwrap();
    if !d.batch {
        return Err(err(StatusCode::NOT_FOUND, "no such route"));
    }
    d.batches.push(req.hashes.clone());
    d.batch_encodings.push(req.encodings.clone());
    let zstd = d.batch_zstd && req.encodings.iter().any(|e| e == ENCODING_ZSTD);
    let mut out = match zstd {
        true => leep_core::blob_batch::Encoder::with_zstd(),
        false => leep_core::blob_batch::Encoder::new(),
    };
    for (sent, h) in req.hashes.iter().enumerate() {
        if d.batch_cap.is_some_and(|c| sent >= c) {
            break;
        }
        let packed = d
            .blobs
            .get(h)
            .filter(|_| zstd)
            .and_then(|b| leep_core::blob_batch::pack(b));
        match (d.blobs.get(h), packed) {
            (None, _) => out.missing(h),
            (Some(_), _) if d.corrupt.contains(h) => out.blob(h, b"definitely not the right bytes"),
            (Some(b), Some(mut f)) if d.zstd_damaged.contains(h) => {
                let mid = f.len() / 2;
                f[mid] ^= 0xff;
                out.zstd(h, b.len() as u64, &f)
            }
            (Some(b), Some(_)) if d.zstd_long.contains(h) => {
                let mut longer = b.clone();
                longer.extend_from_slice(b"and more");
                let f = leep_core::blob_batch::pack(&longer).unwrap();
                out.zstd(h, b.len() as u64, &f)
            }
            (Some(b), Some(f)) => out.zstd(h, b.len() as u64, &f),
            (Some(b), None) => out.blob(h, b),
        }
    }
    Ok(out.finish())
}

/// `POST /v1/submit` of a change stored and not landed.
async fn submit(State(s): State<Shared>, body: Bytes) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut d = s.lock().unwrap();
    d.submits += 1;
    if !d.submit {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    if let Some(code) = d.submit_refuse {
        return (StatusCode::from_u16(code).unwrap(), "refused by proxy").into_response();
    }
    if d.submit_limited > 0 {
        d.submit_limited -= 1;
        return err(StatusCode::TOO_MANY_REQUESTS, "over the rate").into_response();
    }
    let parts = leep_core::submit::decode(&body).unwrap();
    assert!(parts.land.is_none(), "leep commit does not land");
    let files = leep_core::blob_batch::decode_upload(parts.files, MAX_BLOB_UPLOAD_BATCH).unwrap();
    let count = files.len() as u32;
    for (h, data) in files {
        d.blobs.insert(h, data.to_vec());
    }
    let id = d.insert(serde_json::from_slice(parts.changeset).unwrap());
    Json(leep_core::api::SubmitStored {
        files: count,
        changeset: Some(id),
        notices: vec![],
    })
    .into_response()
}

/// `POST /v1/blobs/upload`: every blob's hash checked before any is kept,
/// as the server does; `upload_refuse` answers like a proxy instead.
async fn blob_upload(
    State(s): State<Shared>,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // The real server refuses any other type before it reads the body.
    if headers
        .get(axum::http::header::CONTENT_TYPE)
        .is_none_or(|v| v != "application/octet-stream")
    {
        return err(StatusCode::UNSUPPORTED_MEDIA_TYPE, "wrong content type").into_response();
    }
    // A client that gave up closed the connection part way.
    let Ok(body) = axum::body::to_bytes(body, usize::MAX).await else {
        return err(StatusCode::BAD_REQUEST, "body cut short").into_response();
    };
    let hang = {
        let mut d = s.lock().unwrap();
        let hang = d.upload_hang > 0;
        if hang {
            d.upload_hang -= 1;
            d.uploads_hung += 1;
        }
        hang
    };
    if hang {
        // Longer than any test; the client's timeout ends it.
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        return err(StatusCode::GATEWAY_TIMEOUT, "held").into_response();
    }
    let refuse = {
        let mut d = s.lock().unwrap();
        d.uploads_arrived += 1;
        let refuse = d.upload_refuse_next > 0;
        if refuse {
            d.upload_refuse_next -= 1;
            d.uploads.push(Vec::new());
        }
        refuse
    };
    if refuse {
        // At most 30 s: a client that sends a single batch gets its answer.
        for _ in 0..6000 {
            if s.lock().unwrap().uploads_arrived >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        return (StatusCode::PAYLOAD_TOO_LARGE, "refused by proxy").into_response();
    }
    let delay = s.lock().unwrap().upload_delay;
    if let Some(t) = delay {
        tokio::time::sleep(t).await;
    }
    let mut d = s.lock().unwrap();
    let items = match leep_core::blob_batch::decode_upload(&body, MAX_BLOB_UPLOAD_BATCH) {
        Ok(items) => items,
        Err(e) => return err(StatusCode::BAD_REQUEST, &e.to_string()).into_response(),
    };
    d.uploads.push(items.iter().map(|(h, _)| *h).collect());
    if !d.upload_batch {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    if let Some(code) = d.upload_refuse {
        return (StatusCode::from_u16(code).unwrap(), "refused by proxy").into_response();
    }
    if items.iter().any(|(h, data)| Hash::of_blob(data) != *h) {
        return err(StatusCode::BAD_REQUEST, "hash mismatch").into_response();
    }
    for (h, data) in &items {
        d.blobs.insert(*h, data.to_vec());
    }
    Json(BlobUploadResponse {
        stored: items.len() as u32 - u32::from(d.upload_short),
    })
    .into_response()
}
