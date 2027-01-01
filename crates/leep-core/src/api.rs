//! The Leep HTTP API (v1): request and response types shared by
//! `leep-server` and `leep-cli`. Bodies are JSON except raw blob bytes.
//!
//! # Endpoints
//!
//! ## Changesets and blobs
//!
//! Blobs, changesets, and reads of the history they make.
//!
//! | Method | Path | Request | Response |
//! |---|---|---|---|
//! | PUT  | `/v1/blobs/{hash}` | raw bytes | 204; 400 unless `hash` is the body's blob hash (BLAKE3 of the raw bytes, docs/FORMATS.md, "Hashing") |
//! | GET  | `/v1/blobs/{hash}` | – | raw bytes, or 404 |
//! | POST | `/v1/blobs/missing` | [`MissingBlobsRequest`] | [`MissingBlobsResponse`]; 400 if over [`MAX_MISSING_BLOBS`] hashes |
//! | POST | `/v1/blobs/batch` | [`BlobBatchRequest`] | many blobs in one `application/octet-stream` answer, framed as docs/FORMATS.md, "Batched blob download", says: the asked blobs in order, each once, a missing one as a `missing` record, stopping before the blob that would take the answer past `max_bytes` (default and cap [`MAX_BLOB_BATCH_BYTES`]) unless it is the first; 400 if over [`MAX_BLOB_BATCH`] hashes; advertised as [`FEATURE_BLOB_BATCH`]; with `encodings: ["zstd"]`, a version 2 answer whose blobs may come as zstd frames, advertised as [`FEATURE_BLOB_BATCH_ZSTD`] (ADR 0148); a query, so a read token may call it (ADR 0111) |
//! | POST | `/v1/blobs/upload` | many blobs in one `application/octet-stream` body, framed as docs/FORMATS.md, "Batched blob upload", says: at most [`MAX_BLOB_UPLOAD_BATCH`] blob records, each hash once, the body at most [`MAX_BLOB_UPLOAD_BATCH_BYTES`] (and `--max-blob-bytes`) | [`BlobUploadResponse`]; 400 (nothing stored) if the framing is bad, a record is not a blob, a hash is repeated or a blob's bytes do not hash to its hash; 413 if the body is over the cap; 200 means every blob is stored and claimed as a `PUT` stores and claims it; advertised as [`FEATURE_BLOB_UPLOAD_BATCH`]; a write (ADR 0134) |
//! | POST | `/v1/changesets?squash_of=T` | [`Changeset`] | [`CreateChangesetResponse`] (with `notices` for the creator's session, ADR 0096). `squash_of` (optional, [`CreateChangesetQuery`]) claims the changeset is a squash of `T`: one parent P, `T`'s tree, P in `T`'s history. A claim that fails, or whose list of held changesets would pass [`crate::squash_of::MAX_SQUASH_HOLDS`], is 400 and stores nothing; one that holds is kept in a `squash-of-v1` row written only if this write inserts the changeset, and named in `squash_of` (ADR 0129) |
//! | GET  | `/v1/changesets/{id}` | – | [`ChangesetInfo`] (`id` may also be a revision as for `/v1/resolve/{rev}`, with `/` sent as `%2F`; the answer then carries [`RESOLVED_HEADER`]; ADR 0082) |
//! | GET  | `/v1/resolve/{rev}` | – | [`ResolveResponse`] (`rev` = ref name, full 64-hex id or short tag name, optionally followed by `~N` / `^N` steps; 404 if a step walks past a root, 400 if the suffix is malformed or uses `@{...}`; ADR 0064) |
//! | GET  | `/v1/resolve-prefix/{prefix}` | – | [`ResolvePrefixResponse`] (the one changeset whose id starts with `prefix`, 4 to 64 hex digits in any case; 404 if none; 400 [`AmbiguousPrefixResponse`] listing up to 10 `candidates` if several; 400 if the prefix is shorter than 4 digits, longer than 64 or not hex; ADR 0035) |
//! | GET  | `/v1/tree/{id}?path=dir` | – | [`TreeResponse`] (one directory level) |
//! | GET  | `/v1/files/{id}?prefix=dir&limit=n&after=cursor` | – | [`FilesResponse`] (recursive listing, sorted by path; without `limit` the whole listing, as before; `limit` is capped at [`MAX_PATHS_LIMIT`], 0 or not a number is 400; `after` is a page cursor) |
//! | GET  | `/v1/file/{id}?path=p` | – | raw bytes + `x-leep-kind` header, or 404 |
//! | GET  | `/v1/log/{id}?path=p&limit=n&author=a&extra=k:v` | – | [`LogResponse`] (newest first; `limit` defaults to 100, capped at 10000). `author` is a case-insensitive substring; `extra` repeats, is ANDed, and is `key:value` (exact) or `key` (present). `limit` counts matches. With `path` the walk follows the path-history index; without it, or for `author` and `extra`, a selective filter scans changesets linearly. `follow=true` (needs a file `path`; 400 otherwise) continues the history of a renamed file under its old name and marks entries with `path_at` and `renamed` (ADR 0016). `after` is a page cursor. `fields=summary` answers [`LogSummaryResponse`] instead: the same entries, cursors and fields, each entry a [`LogSummaryEntry`] (the message's first line, `agent.*` keys, the number of changed paths, no paths); `fields=full` is the default; anything else is 400. `id` may also be a revision as for `/v1/resolve/{rev}`, with `/` sent as `%2F`: the answer then carries [`RESOLVED_HEADER`], and later pages are asked for by that id (ADR 0082) |
//! | GET  | `/v1/last-change/{id}?path=p` | – | [`LastChangeResponse`] (the newest changeset reachable from `id` that changed file or directory `p`, answered from the path-history index; a deleted path answers with the deleting changeset; 404 if `p` never existed) |
//! | GET  | `/v1/diff?from=a&to=b&prefix=dir&renames=bool&rename_threshold=n&limit=n&after=cursor` | – | [`DiffResponse`] (`from` omitted = empty tree; `renames=true` adds detected renames, `rename_threshold` is 0 to 100 and defaults to 50, anything else is 400; ADR 0016. `limit` and `after` page `entries` as for `/v1/files`; each rename rides on the page holding its `to` entry) |
//! | GET  | `/v1/blame/{id}?path=p` | – | [`BlameResponse`] (with per-changeset [`ChangesetSummary`]) |
//! | GET  | `/v1/log/{id}/lines?path=p&start=s&end=e&limit=n&after=cursor` | – | [`LineLogResponse`] (the changesets that changed lines `s` to `e` of file `p`, newest first, through renames and merges, each with the range's text before and after; `limit` defaults to 100, capped at 1000; a page also ends at 64 MiB read, 5 s or 4 MiB of text as sent, after at least one version's step, which can pass the bytes and time by what ADR 0144 says; a range past the end, a file at `id` that is not text, over 16 MiB or over 1,000,000 lines, or a bad `after` is 400; a blame-class read; servers that list `line-log` in `features`; ADR 0144) |
//! | GET  | `/v1/provenance/{id}?path=prefix&limit=n` | – | [`ProvenanceResponse`] (who and what made the changesets reachable from `id`; `limit` defaults to 10000, capped at 10000) |
//! | GET  | `/v1/search/{rev}?q=text&regex=bool&i=bool&path=dir&glob=g&limit=n&after=cursor` | – | [`SearchResponse`] (`rev` = ref name or full id; `limit` defaults to 100, capped at 1000; booleans are `true` or `false`; a bad regex is 400, an unknown `rev` 404; `after` is a page cursor) |
//! | GET  | `/v1/merge-base?a=x&b=y[&squashes=1]` | – | [`MergeBaseResponse`] (`base` counts no squash; with `squashes=1`, `bases`, `squash` and `squashes_counted` say what `leep merge` counts, ADR 0129) |
//!
//! ## Refs and lands
//!
//! Moving refs, landing, merging and rebasing, and the checks that gate a land.
//!
//! | Method | Path | Request | Response |
//! |---|---|---|---|
//! | GET  | `/v1/refs` | – | [`RefsResponse`] |
//! | GET  | `/v1/refs/{name}` | – | [`RefResponse`] |
//! | POST | `/v1/refs/{name}` | [`CasRefRequest`] | [`CasRefResponse`] (409 if it lost; 404 `not_found`, naming the id, if `new` is a changeset the server does not hold, and nothing moves; 400 without `new`, which is `null` to delete the ref) |
//! | GET  | `/v1/reflog?before=seq&limit=n&after=cursor` | – | [`RefLogResponse`] (every ref move, newest first; `limit` defaults to 50, capped at 1000; `before` returns entries with a smaller `seq`; `after` is a page cursor, and with `before` is 400) |
//! | GET  | `/v1/reflog/{name}?before=seq&limit=n&after=cursor` | – | [`RefLogResponse`] (the moves of one ref; an unknown or never-moved ref is an empty list) |
//! | POST | `/v1/changesets/{id}/checks` | [`PostCheckRequest`] | [`PostCheckResponse`] (records a check result; the poster is the token's name; 403 unless the token's `checks` names the check, or if the token created the changeset (or the original of a rebased copy); 400 without authentication or when no ref's first-parent chain holds the changeset; 404 if the changeset is unknown; a pass that completes a ref's required checks promotes `green/<ref>`; ADR 0091) |
//! | GET  | `/v1/changesets/{id}/checks?ref=r` | – | [`ChecksResponse`] (the newest result of every check the server knows by name, and the green refs that hold the changeset; with `ref`, also the checks the checks policy requires for that ref, by name or pattern, and the ones with no result on the changeset) |
//! | GET  | `/v1/refs/{name}/checks` | – | [`RefChecksResponse`] (the ref's head, its known-good `green/<name>`, how far green is behind, and whether the head is red; 404 if the ref does not exist; a ref literally named `{name}/checks` is answered as that ref only when `name` does not exist; ADR 0091) |
//! | GET  | `/v1/refs/{name}/culprits?bad=rev&good=rev&limit=n&before=seq` | – | [`CulpritsResponse`] (suspects: the lands in the range, the ref log entries of `name` above `good` up to the one that brought `bad`, newest first; `limit` defaults to 100, capped at 500, and `before` pages by the previous page's `next`; finding `bad`'s entry reads at most 1024 entries (`truncated`); `good` defaults to `green/<name>` and `bad` to the head; never a verdict: a land whose test fails only together with a later one shows that later one as a suspect too; 400 if `bad` is at or below green (without `good`), `good` is not below `bad`, or `bad` is not on the ref; a ref literally named `{name}/culprits` is answered as that ref only when `name` does not exist; ADR 0091) |
//! | GET  | `/v1/refs/{name}/overlaps` | – | [`ReviewOverlapsResponse`] (the open `review/` refs moved in the last 14 days that change files `name` changes against its fork from the default ref, as the `review_ref` notices a land on it carries: at most three, most recently moved first, leaving out refs below or above it in one stack and refs the default ref holds (a ref found held stays out until it moves, even if the default ref moves back below it); a shared file counts only when the default ref's head has it otherwise (content or kind; absent from both is the same), compared after the notices are worked out, at most 64 files per answer, within 500 ms of the request here and within 40 ms of the 50 ms a land waits, a file past them, whose lookup fails or not compared in time counting; only each ref's first 2,000 changed paths, in path order, are compared; `pending` while some refs are still being worked out in the background, which can last as long as the server is busy or the default ref does not exist, so a client limits how long it asks; empty for the default ref and refs outside `review/`; 404 if the ref does not exist; counts against the `log_filtered` read class; a ref literally named `{name}/overlaps` is answered as that ref only when `name` does not exist; ADR 0140) |
//! | GET  | `/v1/review-refs?path=p&limit=n` | – | [`ReviewRefsResponse`] (the open `review/` refs that change `p`, or a path below it, against their fork from the default ref, with the same rules as `/v1/refs/{name}/overlaps`: moved in the last 14 days, not held by the default ref, the most recently moved first; a ref whose files under `p` are all as the default ref's head has them is left out; up to 1,000 files per answer are compared with the default ref's head, and an entry's `uncompared` counts the files it names that were not; `limit` defaults to 20, capped at 200, and refs are checked past it within the same 500 ms; only each ref's first 2,000 changed paths, in path order, are looked at, and a ref whose cut may hide files at or below `p` is counted in `cut` and marked `cut`, named or not; open refs past `limit`, refs not reached within 500 ms and refs whose check failed are counted in `more`; `pending` while some refs are still being worked out in the background or moved during the answer; 400 for an empty or invalid `p`; counts against the `log_filtered` read class; advertised as [`FEATURE_REVIEW_REFS`]; ADR 0140) |
//! | POST | `/v1/merge` | [`MergeRequest`] | [`MergeResponse`] |
//! | POST | `/v1/rebase` | [`RebaseRequest`] | [`RebaseResponse`] |
//! | POST | `/v1/landed-copies` | [`LandedCopiesRequest`] | [`LandedCopiesResponse`] (for each changeset, the server's rebased copy of it that `onto`'s history already holds, found as a land finds one; needs a write token, like `/v1/rebase`; at most [`MAX_LANDED_COPIES`] changesets, else 400; 404 if `onto` or an asked changeset is unknown; 400 when a copy's chain of copies is too long to follow and 500 when a row on it is damaged, as for a land; advertised as [`FEATURE_LANDED_COPIES`]; ADR 0135) |
//! | POST | `/v1/land` | [`LandRequest`] | [`LandResponse`], sent as [`LandAnswer`] with `notices` beside it (ADR 0096; on a `review/` ref also `review_ref` notices, with or without a session, ADR 0140), and `moved` and `skipped` from servers that report them (ADR 0135), and `session_ended: false` after a land onto a review ref, which ends no session (ADR 0095, amendment of 2026-12-28; advertised as `review-land-keeps-session`) (`create: false` refuses to create a missing `target_ref` with 404; absent creates it, as before; ADR 0036. `land_id` makes retries idempotent at any age; ADR 0057) |
//! | POST | `/v1/land/check` | [`LandCheckRequest`] | [`LandAnswer`]: what a land of the same request onto the ref's head now would answer, landing, storing and moving nothing (ADR 0060 section 3). `attempts` is 0; a move names the copy the land would make, which is not stored, and a conflict's `clean` names merged text no store holds. `moved` and `skipped` as for a land; never `notices`. The same refusals as a land (scopes, policy, tag, `green/`, missing ref, reused land id); needs a write token and is the `land_check` read class (503 when full). With `squash`, the changeset to check is the squash in the body, not stored (ADR 0129). Advertised as [`FEATURE_LAND_CHECK`]. With `conflicts_first`, on a server advertising [`FEATURE_LAND_CHECK_CONFLICTS_FIRST`]: a land refused for review whose first blocker is a path waiting for an approval, that would also conflict, answers 200 with the conflicts and `refused`, the plain check's code and words; any other answer is as without it (ADR 0060, amendment of 2026-12-27) |
//! | POST | `/v1/submit` | a small change in one `application/octet-stream` body, framed as docs/FORMATS.md, "Submit", says: its changeset as `POST /v1/changesets` takes it, its [`SubmitLand`] (or none, to store the change and land nothing), and its files as `POST /v1/blobs/upload` takes them, each named by the changeset; at most [`MAX_SUBMIT_BYTES`] in all (and `--max-blob-bytes`, `--max-json-body-bytes`) | [`SubmitResponse`]: what the three requests would have answered, run one after the other: the files are durable before the changeset is stored, and the changeset before the ref moves. A refusal has the status, code and headers of the request it stands for, with a [`SubmitStored`] as `submitted` beside the error when the create or the land refused or failed, so a retry need not send that again; without `submitted` some of it may be stored all the same (the 408 of the one request timeout over all three, an upload that failed part of the way, a land whose answer the server could not read). A land should name a `land_id`: sent again without one, a land that went through is known only while it is near the ref's head (ADR 0021, 0057). The ref scope is checked before anything is stored. 413 if the body is over the cap; needs a write token and counts as three writes against its rate; advertised as [`FEATURE_SUBMIT`] (ADR 0150) |
//! | POST | `/v1/refs/{name}/rebase-onto` | [`RebaseOntoRequest`] | [`RebaseOntoResponse`] (replays the ref's first-parent stack above `expected_base` onto `onto` and moves the ref once, ordered with lands; 409 if the merge base of the head and `onto` is not `expected_base`; 422 `not_forward` on a `--protect-ref` ref; needs a write token; ADR 0062) |
//!
//! ## Review
//!
//! Reviews, review requests and signatures (see [Reviews](#reviews) and [Signatures](#signatures) below).
//!
//! | Method | Path | Request | Response |
//! |---|---|---|---|
//! | POST | `/v1/changesets/{id}/signatures` | [`AddSignatureRequest`] | [`AddSignatureResponse`] (400 if the signature is bad or the key is not trusted; 404 if the changeset is unknown) |
//! | GET  | `/v1/changesets/{id}/signatures` | – | [`SignaturesResponse`] (trusted signatures, re-verified on read) |
//! | POST | `/v1/changesets/{id}/reviews` | [`AddReviewRequest`] | [`AddReviewResponse`] (the reviewer is the token's name, or the body's `reviewer` for a `review_for` token and 403 for any other; 400 without authentication; 404 if the changeset is unknown) |
//! | GET  | `/v1/changesets/{id}/reviews` | – | [`ReviewsResponse`] |
//! | GET  | `/v1/changesets/{id}/review-status?ref=main` | – | [`ReviewStatusResponse`] (`ref` defaults to `main`; `review_required` says whether a land of this one changeset there is judged by its reviews, from the land's own policy; `unreadable_by` names the stored reviews that cannot be read, which count as rejections; `approvable`, for a write token only, says per owned path whether an owner may approve it now) |
//! | POST | `/v1/review-requests` | [`CreateReviewRequest`] | [`CreateReviewRequestResponse`] (ask for a review of `changeset` before it lands on `target_ref`; the requester is the token's name; `reviewers` must be tokens that may review, and default to the owners of the paths the changeset still needs approved; an open request of the same requester, changeset, ref and reviewers is answered instead of a second one; 400 without authentication; 404 if the changeset is unknown, or `target_ref` is missing and no land policy covers it; 400 `too_many_review_requests` when the requester already has 100 open; ADR 0086) |
//! | GET  | `/v1/review-requests?reviewer=n&requester=n&changeset=id&ref=r&state=s&open=bool&before=id&limit=n` | – | [`ReviewRequestsResponse`] (newest first; `reviewer` matches requests that name it and requests open to any reviewer made by someone else; `state` is `open`, `landed` or `withdrawn`, `open=true` is `state=open` and `open=false` every closed state; `limit` defaults to 50, capped at 500; `before` pages by id; `requester=me` and `reviewer=me` name the caller, always, so a token really named `me` is found that way only by itself (others list without the filter and read `requester`), the answer's `me` names who that was, and without authentication it is 400; advertised as [`FEATURE_REVIEW_REQUESTS_ME`]; ADR 0086) |
//! | GET  | `/v1/review-requests/{id}` | – | [`ReviewRequestEntry`] (404 if unknown) |
//! | POST | `/v1/review-requests/{id}/withdraw` | – | [`ReviewRequestEntry`] (only its requester may; 403 otherwise; a request no longer open is answered as it is) |
//!
//! ## Sessions and notes
//!
//! What agents are working on, and what they leave for each other.
//!
//! | Method | Path | Request | Response |
//! |---|---|---|---|
//! | POST | `/v1/sessions` | [`DeclareSessionRequest`] | [`DeclareSessionResponse`] (declare or update the caller's session of `session`, keyed by (principal, `session`); absent fields are kept; the principal is the token's name, `anonymous` without authentication; 400 `too_many_sessions` when starting one would give the principal more than 1000 active; 404 if sessions are off; ADR 0095; `notices` holds overlaps and possible duplicates, ADR 0096) |
//! | GET  | `/v1/sessions?path=p&task=k&principal=n&session=k&mine=bool&state=s&all=bool&before=id&limit=n` | – | [`SessionsResponse`] (newest first; `path` matches sessions whose scope, claims or touched paths are `p`, a directory above it, or below it; `state` is one state, default `active` (which includes `idle`); `all=true` every state; `mine=true` the caller's own; `limit` defaults to 50, capped at 500; `before` pages by id; ADR 0095) |
//! | GET  | `/v1/sessions/{id}` | – | [`SessionEntry`] (404 if unknown) |
//! | DELETE | `/v1/sessions/{id}` | – | [`SessionEntry`] (ends it as `abandoned`; only its principal may, 403 otherwise; an ended session is answered as it is) |
//! | GET  | `/v1/sessions/{id}/overlaps` | – | [`OverlapsResponse`] (every overlap of the session now, every level, highest first, at most 50; 404 if unknown; ADR 0096) |
//! | GET  | `/v1/notices` | – | [`NoticesResponse`] (notices for the caller's session named by `Leep-Session`, at most 3, each said once; empty without the header; ADR 0096) |
//! | POST | `/v1/context` | [`ContextRequest`] | [`ContextPack`] (what the server knows that bears on a task, assembled without a model: files (the request's paths, files where the task's identifiers occur, files that changed with the paths), owners and `carry` directives, the newest change to each file and who made it, live work overlapping them, the ref's known-good state and suspects touching them, possible duplicates of the task, notes on the files and the directories above them (ADR 0098: endorsed, then human, then agent; stale agent notes left out; agent notes as titles only); deterministic; cut to `budget_bytes` by per-section quotas, `cut` saying what was left out; a part that fails or runs out of time is listed in `omitted` and the rest still comes; a read: a read token may call it, and it marks no notice said; 404 if `ref` does not exist; ADR 0097) |
//! | POST | `/v1/notes` | [`AddNoteRequest`] | [`NoteEntry`] (a note on a path or changeset, written by the caller's token: `trust` is `human` for a `"kind": "human"` token, else `agent`; a path anchor is resolved at `at` (default the caller's session's target ref, else the default ref) and must exist there; 400 `too_many_notes` past 200 open notes of the principal, 429 `rate_limited` past 30 in an hour or 100 in a day; `supersedes` replaces an open note of the caller's (403 another's, 409 one not open); needs a write token; 404 if notes are off; the same open note of the caller's (same kind, trust, anchor, lines, title and body, and for a file the same text, for a review request the same changeset), in the same session or none, written in the last 10 minutes and not superseding one, is answered with `repeat: true` instead of written twice; ADR 0098) |
//! | GET  | `/v1/notes?path=p&changeset=id&anchor_ref=r&review=n&principal=n&mine=bool&state=s&all=bool&before=id&limit=n&ref=r` | – | [`NotesResponse`] (newest first; `path` matches notes on `p` and on directories above it, planned ones (`anchor_type: planned`, ADR 0115) included; `path` may be given up to 100 times, matching notes on any of them, each note once, with at most 384 paths and directories above them in all (400 past either cap) (a server from before this refuses a repeated `path` with 400), every other parameter at most once (400); `anchor_ref` notes on a ref, `review` notes on a review request; `state` one state, default `open`; `all=true` every state; `limit` 50, at most 100; title, body and anchor only under `untrusted`; `stale` and `endorsed` judged at `ref`'s head, or at the revision `ref` names when it is no ref (a working copy sends its base's id; ADR 0115) (default the server's default ref; 404 if `ref` names nothing); a planned note is never stale, a ref note is stale once its ref is gone and a review note once its request closed, by the same function as the context pack's notes; ADR 0098) |
//! | GET  | `/v1/notes/{id}?ref=r` | – | [`NoteEntry`] (404 if unknown; `stale` judged at `ref`'s head as for the listing; the answers of `POST /v1/notes` and `DELETE /v1/notes/{id}` carry no `stale`) |
//! | DELETE | `/v1/notes/{id}` | – | [`NoteEntry`] (retracts it; only its principal may, 403 otherwise; a closed note is answered as it is) |
//! | POST | `/v1/notes/{id}/report` | `{}` | [`ReportNoteResponse`] (an open agent note nobody endorsed is hidden at once; a human or endorsed note is hidden only when the reporter is a human owner of its path (as for endorsing), otherwise only counted) |
//! | POST | `/v1/notes/{id}/endorse` | `{}` | [`NoteEntry`] (a human owner vouches for an open, fresh path note: the token must be `kind: human`, may review, must be named by `OWNERS` for the anchor at the default ref's head, and must not be the note's writer (403 otherwise); a closed, expired or stale note is 409; an endorsement keeps the note a year and endorsing again renews it; it lapses while the note is stale; ADR 0098) |
//!
//! ## Events
//!
//! Coordination events, to follow without polling.
//!
//! | Method | Path | Request | Response |
//! |---|---|---|---|
//! | GET  | `/v1/events?after=cursor&session=k&paths=p&kinds=k&wait=s` | – | [`EventsResponse`] (coordination events after `after` (`ref.landed` for every land), oldest first: ids, states and paths, never agent-written text, paths under `untrusted`; without `after` the current tail and no events; `kinds` (repeated or comma-separated) and `paths` (repeated, at most 16) filter; `session` names the caller's own session and keeps the events of other sessions on its paths or task; `wait` (0 to 30 seconds) holds the answer until something matches; at most 500 events or 256 KiB, `more` when there is more now; with `Accept: text/event-stream` the same events as a stream, `id:` the cursor, resumed by `Last-Event-ID`, a comment every 15 s, closed after 10 minutes or with `event: reset` when the reader falls behind; 410 [`CursorExpiredResponse`] for a cursor older than the 24 h kept; 503 `Leep-Refused: events` past 10,000 waiting per server or 64 per principal; 503 `Leep-Refused: events-lock` when the store's events lock stayed held for 2 s, safe to send again (a stream already open ends instead, and its reader resumes from `Last-Event-ID`); 404 if events are off; ADR 0099) |
//!
//! ## Auth
//!
//! Who the caller is, logging in, and child identities.
//!
//! | Method | Path | Request | Response |
//! |---|---|---|---|
//! | GET  | `/v1/whoami` | – | [`WhoAmIResponse`] (the calling token's name, role, optional `author`, and the checks it may post; null when authentication is off; with `lineage`, `grants` and `expires`, ADR 0112) |
//! | POST | `/v1/agents` | [`SpawnAgentRequest`] | [`SpawnAgentResponse`] (create the child identity `<caller>/<name>` and return its token, once; needs the `spawn` grant; 422 `invalid` naming the rule when a grant would be wider than the caller's (`POST /v1/auth/agent` answers 403 `forbidden` for the same rule); a name may be issued again; ADR 0112, 0119) |
//! | GET  | `/v1/agents` | – | 410: identities are signed tokens that no server stores (ADR 0119), so there is nothing to list |
//! | DELETE | `/v1/agents/{name}` | – | 410: to revoke one, the operator lists its name or `jti:<id>` in the tokens file's `signed.revoked` (ADR 0119) |
//! | GET  | `/v1/auth/config` | – | [`AuthConfigResponse`] (how a client may log in; needs no token; ADR 0117) |
//! | POST | `/v1/auth/github` | [`GithubLoginRequest`] | [`IssuedToken`] (exchange a GitHub token for a Leep one; needs no token; 404 `login_unavailable` where it is not set up, 503 `login_unavailable` when the server cannot sign the token; 401 `unauthorized` when GitHub refuses the token or it was not issued to this server's GitHub app; 403 `forbidden` for a GitHub user this server does not admit; 409 `invalid` when the login's name is taken by a token in the tokens file; 502 `internal` when GitHub cannot be reached; ADR 0117) |
//! | POST | `/v1/auth/agent` | [`AgentTokenRequest`] | [`IssuedToken`] (a child token with at most the caller's grants; 403 when it asks for more; 404 `login_unavailable` on a server that signs no tokens, 503 `login_unavailable` when it cannot sign one; ADR 0119) |
//!
//! ## Admin
//!
//! Probes and settings of the whole store.
//!
//! | Method | Path | Request | Response |
//! |---|---|---|---|
//! | GET  | `/v1/health` | – | `"ok"` (liveness: the process is up and serving HTTP; checks nothing else). Like every answer, it carries `Leep-Version` and `Leep-Features` ([`crate::version`], ADR 0120) |
//! | GET  | `/v1/ready` | – | [`ReadyResponse`] (readiness: 200 `{"status":"ready","features":[...]}` when the metadata and blob stores each answered a cheap read within the server's ready timeout, else 503 with `failed` naming the stores; `features` lists optional behaviours such as `land-id`, ADR 0057) |
//! | GET  | `/v1/git/style` | – | [`GitStyleResponse`] (the store's git commit style, or null if none was recorded; ADR 0090) |
//! | POST | `/v1/git/style` | [`GitStyleRequest`] | [`GitStyleResponse`] (records the style when none is; the same style again is answered as it is; another is 409, since it is chosen once; an unknown style is 400; needs a write token; ADR 0090) |
//!
//! # Requests and errors
//!
//! Ref names may contain `/` (e.g. `release/1.0`); `{name}` and `{rev}` match
//! the rest of the path. Every ref write (`POST /v1/refs/{name}` and the
//! `target_ref` of `land`) checks the name against the rules in
//! docs/FORMATS.md, "Ref names", and answers 400 if it breaks them. Refs
//! under `tags/` are tags: they can be created (`expected: null`) or deleted
//! (`new: null`) but a move from one changeset to another is 400, and `land`
//! onto one is 400. `new` must be in the body: one without it, or with it
//! misspelled, is 400 and deletes nothing. Deleting a ref that a land policy
//! protects is 400.
//! `{rev}` tries a ref, then a full id, then `tags/{rev}`.
//!
//! A path in a query names a repository path once its empty and `.`
//! components are dropped: `src//lib`, `./src/lib` and `/src/./lib/` all name
//! `src/lib`, and `.` names the root. This holds for the `path` of `tree`,
//! `log`, `provenance`, `last-change`, `review-refs`, `file`, `blame`, the
//! line log and `search`, and the `prefix` of `files` and `diff`; a
//! `last-change`, `review-refs`, `file`, `blame` or line log path that
//! names the root is 400. `..` is not resolved: it names nothing, or is
//! 400 where the path is checked (a followed log, `last-change`,
//! `review-refs`, `file`, `blame`, the line log).
//!
//! The coordination paths read the same way once surrounding spaces are
//! dropped: a session's `scope` and `claims`, the `path` of `GET
//! /v1/sessions` and `GET /v1/notes`, the `paths` of `GET /v1/events`, a
//! note's path or planned anchor, and the `paths` of `POST /v1/context`. A
//! value that names the root keeps the answer it had: a filter leaves out
//! `""`, `/` and `./` as before, and `.` is 400. An agent's
//! path-scope grant keeps its own rule, which drops only a leading `./` and
//! trailing `/`, and refuses `src//a`, `src/./a` and `/src/a`.
//!
//! A `POST` body is sent with `Content-Type: application/json` and a `PUT`
//! body with `application/octet-stream`; another type is 415 `invalid`. A
//! request with no `Content-Type` is accepted only when it carries an
//! `Authorization` header, as blob uploads from older clients did. A server
//! without authentication refuses, with 403 `forbidden`, a request that has
//! an `Origin` header or whose host is not `localhost`, an IP address or a
//! name the server allows (`--allow-host`); the probes are exempt.
//!
//! Errors are `{"error": "...", "code": "..."}` ([`ErrorResponse`]):
//! `Error::Invalid` → 400, `Error::Policy` → 422, `Error::NotFound` → 404 (but a
//! tree node missing below a changeset that exists → 500 `internal`, logged as a
//! WARN under the `request_id`: damage or a lost read, not a missing changeset
//! or path), CAS loss and
//! `Error::Conflict` (e.g. a land that kept losing to concurrent lands) →
//! 409 with `retry: true`, `Error::Stale` (a note no longer open or stale,
//! a rebase's expected base that moved, a git style already chosen, an
//! agent name used before) → 409 with `retry: false` and the same
//! `cas_lost` code, `Error::Indexing` → 503 with `Retry-After` and [`IndexingInfo`]
//! (ADR 0058), `Error::DatabaseUnavailable` (the server could not reach its
//! Postgres database or got no connection to it: a pool timeout, a refused or
//! reset connection, a database starting up, shutting down or out of
//! connections) → 503 `unavailable` with `Retry-After: 2` and without
//! [`REFUSED_HEADER`], since a statement or a commit may have taken effect
//! before the database stopped answering; its `error` says that, and to try
//! again, and never names the database (the driver's words are in the server
//! log), anything else → 500, whose `error` is a generic message:
//! the detail is in the server log under the response's `request_id`.
//!
//! # Error codes
//!
//! `code` names the condition so clients need not match `error` text. The
//! list is a stable contract: a code keeps its meaning, new codes may be
//! added, and a client treats an unknown or absent code (older servers send
//! none) by its HTTP status. `error` stays human-readable and may change.
//!
//! | Status | `code` | Condition |
//! |---|---|---|
//! | 422 | `needs_review` | a land onto a ref whose review policy some changeset does not meet |
//! | 422 | `not_signed` | a land onto a ref that needs every changeset signed by a trusted key |
//! | 422 | `not_forward` | a move of a land-policy-protected ref, or of a protected ref (`--protect-ref`), that is not a fast-forward |
//! | 422 | `promotion_only` | a land onto, create or move of any `green/` ref, or a delete of one the checks policy names: only the server moves known-good refs (ADR 0091) |
//! | 400 | `tag_immutable` | a move of a tag, or a land onto one |
//! | 400 | `land_id_reused` | a land id the ref already recorded for another changeset (ADR 0057); `land` ([`LandRefusal`]) carries the record |
//! | 400 | `invalid_name` | a ref name that breaks the rules in docs/FORMATS.md, "Ref names" |
//! | 400 | `ambiguous_prefix` | a short id matching several changesets ([`AmbiguousPrefixResponse`]) |
//! | 400 | `cursor_unrepresentable` | a paged `GET /v1/files` or `/v1/diff` whose page ends at a path too long for a cursor: repeat the request without `limit` |
//! | 400 | `too_many_review_requests` | a review request from a principal with [`crate::review_request::MAX_OPEN_REQUESTS`] open ones already (ADR 0086) |
//! | 400 | `too_many_sessions` | a session declared by a principal with [`crate::coord::MAX_ACTIVE_PER_PRINCIPAL`] active ones already (ADR 0095) |
//! | 400 | `too_many_notes` | a note from a principal with as many open notes as the server allows (ADR 0098) |
//! | 400 | `invalid` | any other bad request; also sent with other statuses (410, 415, 422) that no code here names |
//! | 401 | `unauthorized` | no token, or an unknown one |
//! | 401 | `token_expired` | a known token past its `expires` (ADR 0007): fetch a new one; retrying will not help. For a spawned identity (`parent/name`, ADR 0112) the message names the spawner to ask and the `leep agent spawn` it runs |
//! | 401 | `token_revoked` | a signed token the operator revoked, or whose root may no longer spawn (ADR 0117, 0119): ask for a new one; a spawned identity is told whom, as for `token_expired` |
//! | 403 | `forbidden` | a `read` token on a write, a `"review": false` token posting a review, or a check result from a token whose `checks` does not name that check or that created the changeset (ADR 0091) |
//! | 403 | `review_lineage` | a verdict from, or a review request to, the changeset's creator or its ancestor or descendant identity (ADR 0113) |
//! | 403 | `out_of_scope` | the identity's ref patterns or path scopes do not cover what the request would land, move or attest (ADR 0112) |
//! | 404 | `login_unavailable` | signed login is not set up on this server (ADR 0117) |
//! | 404 | `ref_missing` | a land onto a missing ref with `create: false` (ADR 0036) |
//! | 404 | `not_found` | anything else that does not exist |
//! | 408 | `timeout` | the request timeout ran out; the request may or may not have applied |
//! | 409 | `cas_lost` | a concurrent update won repeatedly (`retry: true`): read again and retry; or the request was made against a state that has changed, such as a note no longer open or a base that moved (`retry: false`): sending it again does not help until something else changes, so read the new state first |
//! | 409 | `forward_failed` | the land could not reach the server coordinating its ref (`retry: true`); retry (ADR 0056) |
//! | 410 | `cursor_expired` | an events cursor older than the oldest event kept, or from another store ([`CursorExpiredResponse`], ADR 0099) |
//! | 413 | `too_large` | the body is over the server's or the token's limit (`--max-body-bytes`, `--max-blob-bytes`, `--max-json-body-bytes`, `max_body`) |
//! | 429 | `rate_limited` | a request limit (rate or concurrency), or a token over its share of the body budget; see `Retry-After`. The last carries [`REFUSED_HEADER`]: nothing was done, and the request may be sent again |
//! | 500 | `internal` | the server failed |
//! | 502 | `internal` | a service the server depends on could not be reached (GitHub, for `POST /v1/auth/github`) |
//! | 503 | `login_unavailable` | the server could not sign a token it would issue (ADR 0117) |
//! | 503 | `indexing` | the index is too far behind; see `indexing` and `Retry-After` (ADR 0058) |
//! | 503 | `not_leader` | the server no longer coordinates lands on that ref; send again (ADR 0056) |
//! | 503 | `unavailable` | overloaded or busy, including request bodies in flight at the server's limit (`--max-inflight-bytes`), an expensive read whose class is full (`--read-concurrency`) and a land whose ref's queue is full (`--land-queue-batches`), or a metadata database the server cannot reach for now, with `Retry-After` when known: back off and retry. With [`REFUSED_HEADER`] the server refused before any work and the request may be sent again; without it nothing is promised: a write may have taken effect, so a client looks before repeating one that is not safe to repeat (a land under the same land id is) |
//!
//! A 409 error body ([`ErrorResponse`], `cas_lost` or `forward_failed`)
//! carries `retry` from a server that knows the field. An older server leaves it out, and
//! a client then treats the 409 as it always did: absence means neither
//! `true` nor `false`.
//!
//! A lost `POST /v1/refs/{name}` swap is not an error body: it is 409 with
//! [`CasRefResponse`] (`ok: false`). The constants are in [`error_code`].
//!
//! # Request ids
//!
//! A client may send [`REQUEST_ID_HEADER`]. The server keeps
//! a value that passes [`valid_request_id`] (1 to 128 characters of
//! `A-Z a-z 0-9 . _ : / -`) and otherwise picks 32 random hex digits, logs the request
//! under it, answers with it in the same header on every response, and adds
//! it to JSON error bodies as `request_id`.
//!
//! # Index lag (ADR 0058)
//!
//! Log with a path or filters, last-change, blame and search use indexes that
//! one server per group may build behind the head. Such a server never
//! derives them in a request: it scans what is missing up to a budget. Over
//! the budget the request header [`INDEXING_HEADER`] decides: `retry` gets
//! 503, `stale-ok` an answer at the newest indexed first-parent ancestor
//! (`answered_at`, `behind`), and no header a wait, a larger scan, then 503.
//! Successful indexed reads carry [`INDEX_SCANNED_HEADER`].
//!
//! # Server-Timing
//!
//! `GET /v1/log`, `/v1/changesets/{id}` and `/v1/resolve` answer with a
//! `Server-Timing` header naming their phases (`resolve`, `walk` or
//! `fetch`, `encode`) and their metadata reads (`db`, `resolve-db`, with
//! the store calls and round trips in `desc`), for diagnosis only: the
//! names may change and clients must not depend on them (ADR 0082).
//! Hashes and ids are lowercase hex in JSON.
//!
//! # Compression
//!
//! A `GET` of `/v1/files/{id}`, `/v1/tree/{id}`, `/v1/log/{id}`, `/v1/diff`,
//! `/v1/search/{rev}`, `/v1/blame/{id}` or `/v1/refs` whose `Accept-Encoding`
//! offers `zstd` or `gzip` (every `Accept-Encoding` line counts) may be
//! answered with that `Content-Encoding` (zstd when both are offered), when
//! the answer is 200 JSON of 8 KiB to 64 MiB; larger answers go as they
//! are. Every `GET` answer of those routes carries `Vary: Accept-Encoding`,
//! compressed or not. No other route,
//! no error and no streamed answer is compressed, and request bodies must
//! not be (ADR 0149). A client that sends no `Accept-Encoding` gets every
//! answer as before.
//!
//! # Pagination
//!
//! `GET /v1/log`, `/v1/search` and `/v1/reflog` answer one page of at most
//! `limit` items. `GET /v1/files` and `/v1/diff` do too when the request
//! has `limit`; without it they answer the whole list, as they always have. A page that stopped before the end carries `next`, an
//! opaque cursor of at most 4096 URL-safe characters; repeating the request
//! with the same parameters plus `after=<next>` returns the following page
//! (`limit` may change between pages). Concatenated pages equal what one
//! request without a cap would return. A cursor is valid only for the query
//! that produced it: a malformed one, one from another endpoint or query, or
//! one from a server that changed the cursor layout is 400, and the client
//! starts over without `after`. A search cursor pins the revision the first
//! page resolved, so later pages read the same tree if the ref moves. A log
//! page with filters can be empty and still carry `next`; only a missing
//! `next` means the end. Clients that never send `after` see no change except
//! the extra field. Each `/v1/diff` page with `renames=true` detects renames
//! over the whole diff again, so it costs about what the whole diff does; ask
//! without `limit` when you want renames.
//!
//! # Ref log
//!
//! Every successful ref change (create, move, delete) appends a
//! [`RefLogEntry`] in the same atomic step as the change (ADR 0018). `land`
//! records `land`, `POST /v1/refs/{name}` records the request's `operation`
//! (default `cas`), and the entry's `actor` is the token's name, never a name
//! from the body, or null when authentication is off. A client may label its
//! own moves with `operation` and `message` (`leep undo` sends `undo`); the
//! server-owned labels `land`, `import` and `promote` are 400. Refused and
//! lost moves write nothing. Entries are never removed. An entry of a land
//! that carried a `land_id` (ADR 0057) has `land_id` and `land_changeset`
//! (the changeset the land asked for); both are omitted otherwise and by
//! older servers.
//!
//! # Authentication
//!
//! A server started with a tokens file requires `Authorization: Bearer
//! <token>` on every endpoint except `GET /v1/health` and `GET /v1/ready`,
//! which stay public for load balancers and orchestrator probes, and `GET
//! /v1/auth/config` and `POST /v1/auth/github`, which a client calls before
//! it has a token. A missing or unknown token is 401 with
//! `WWW-Authenticate: Bearer`. A `read` token may call every `GET` endpoint and
//! `POST /v1/blobs/missing` and `POST /v1/blobs/batch` (queries); any other
//! request with it is 403. A
//! `write` token may call everything. A server without a tokens file accepts
//! all requests and ignores the header. Both failures use [`ErrorResponse`].
//! This adds behavior only; no type or path changed (FORMATS.md, rule 4).
//! Adding a signature is a `POST`, so it needs a `write` token; listing is a
//! `GET`.
//!
//! # Reviews
//!
//! Reviews are attestations stored beside changesets (ADR 0011). They need
//! authentication: the reviewer is the token's name, and `GET` lists reviews
//! by looking up each known principal, so a server without a tokens file
//! answers all three review endpoints with 400. Servers started with
//! `--require-review REF` or a review policy file answer `POST /v1/land`
//! onto a protected ref with 422 (`changeset X needs review: ...`) unless
//! every changeset the land would add is approved.
//!
//! # Signatures
//!
//! A signature attests to a changeset id and is stored beside the changeset
//! (ADR 0010). The signed bytes are given in docs/FORMATS.md, "Signatures". The
//! server accepts only keys listed in its signing keys file. Servers started
//! with `--require-signatures REF` answer `POST /v1/land` onto `REF` with 422
//! (`changeset X is not signed by a trusted key`) unless every changeset the
//! land would add to the ref is signed.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use crate::check::Outcome;
use crate::review::{Review, Verdict};
pub use crate::review_request::{
    CloseReason, CreatedBy, ReviewOutcome, ReviewRequest, ReviewRequestState,
};
pub use crate::store::{LandId, RefLogEntry};
use crate::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath, TreeEntry};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
    /// Set on a 503 from a query whose index is too far behind (ADR 0058):
    /// what is behind and when to retry. Absent otherwise and from older
    /// servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexing: Option<IndexingInfo>,
    /// What went wrong, as one of the stable [`error_code`] strings, so
    /// clients need not match `error` text. Absent from older servers;
    /// clients may meet codes they do not know and must then go by status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The request's id ([`REQUEST_ID_HEADER`]), which the server's log line
    /// for it carries too. Absent from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Set on a 400 `land_id_reused`: what the land id already recorded, so
    /// a client need not parse `error`. Absent otherwise and from older
    /// servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<Box<LandRefusal>>,
    /// Set on a 409: `true` when the same request may succeed if sent
    /// again (a concurrent update won, a forward failed), `false` when
    /// sending it again does not help until something else changes (the
    /// state it was made against has changed, such as a note no longer
    /// open), so read the new state first.
    /// Absent from older servers, and then says nothing either way: a
    /// client goes by status as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<bool>,
}

impl ErrorResponse {
    pub fn new(error: impl Into<String>) -> Self {
        ErrorResponse {
            error: error.into(),
            indexing: None,
            code: None,
            request_id: None,
            land: None,
            retry: None,
        }
    }

    /// The same error with `code` set (one of [`error_code`]).
    pub fn with_code(mut self, code: &str) -> Self {
        self.code = Some(code.to_string());
        self
    }
}

/// [`ErrorResponse::land`]: a land refused because its `land_id` was already
/// recorded on the ref for another changeset ([`error_code::LAND_ID_REUSED`],
/// ADR 0057).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandRefusal {
    pub land_id: LandId,
    /// The changeset recorded for `land_id`: what the earlier land asked to
    /// land.
    pub changeset: ChangesetId,
    /// The changeset the ref moved to for that land (`changeset` itself or
    /// its rebased copy), when the server knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<ChangesetId>,
}

/// The `code` of an error body ([`ErrorResponse`],
/// [`AmbiguousPrefixResponse`]). A stable contract: a code keeps its meaning
/// forever and new ones may be added, so clients treat an unknown code like
/// an absent one and go by the HTTP status. Older servers send no code;
/// clients then fall back to the status and the `*_MARKER` texts.
pub mod error_code {
    /// 422 (400 before ADR 0085): a land onto a ref whose policy needs
    /// review that some changeset lacks ([`crate::review::NEEDS_REVIEW_MARKER`]).
    pub const NEEDS_REVIEW: &str = "needs_review";
    /// 422 (400 before ADR 0085): a land onto a ref that only accepts
    /// changesets signed by a trusted key ([`crate::signature::NOT_SIGNED_MARKER`]).
    pub const NOT_SIGNED: &str = "not_signed";
    /// 422 (400 before ADR 0085): a move of a land-policy-protected ref, or
    /// of a protected ref (`--protect-ref`), that is not a fast-forward
    /// ([`crate::refname::NOT_FORWARD_MARKER`]).
    pub const NOT_FORWARD: &str = "not_forward";
    /// 422: a land onto, create or move of any `green/` ref, or a delete of
    /// one the checks policy names: only the server moves them, by promotion
    /// ([`crate::check::PROMOTION_ONLY_MARKER`], ADR 0091).
    pub const PROMOTION_ONLY: &str = "promotion_only";
    /// 400: a tag move, or a land onto a tag. Tags are created and deleted,
    /// never moved.
    pub const TAG_IMMUTABLE: &str = "tag_immutable";
    /// 400: a land id the ref already recorded for another changeset
    /// (ADR 0057).
    pub const LAND_ID_REUSED: &str = "land_id_reused";
    /// 400: a ref name that [`crate::refname::validate`] refuses.
    pub const INVALID_NAME: &str = "invalid_name";
    /// 400: a short id that matches several changesets
    /// ([`super::AmbiguousPrefixResponse`]).
    pub const AMBIGUOUS_PREFIX: &str = "ambiguous_prefix";
    /// 400: a paged file listing or diff whose page would end at a path too
    /// long to fit a cursor ([`super::CURSOR_UNREPRESENTABLE_MARKER`]). The
    /// same request without `limit` answers the whole list.
    pub const CURSOR_UNREPRESENTABLE: &str = "cursor_unrepresentable";
    /// 400: a review request from a principal that already has as many open
    /// ones as the server allows
    /// ([`crate::review_request::TOO_MANY_REQUESTS_MARKER`], ADR 0086).
    /// Withdraw some (`leep review cancel`) or wait for them to land.
    pub const TOO_MANY_REVIEW_REQUESTS: &str = "too_many_review_requests";
    /// 400: a session declared by a principal that already has as many
    /// active ones as the server allows
    /// ([`crate::coord::TOO_MANY_SESSIONS_MARKER`], ADR 0095). End some
    /// (`leep session end`) or let them expire.
    pub const TOO_MANY_SESSIONS: &str = "too_many_sessions";
    /// 400: a note from a principal that already has as many open notes as
    /// the server allows ([`crate::coord::TOO_MANY_NOTES_MARKER`], ADR
    /// 0098). Retract or supersede some. (Past the hourly note limit the
    /// answer is 429 [`RATE_LIMITED`].)
    pub const TOO_MANY_NOTES: &str = "too_many_notes";
    /// 410: an events cursor older than the oldest event kept, or from
    /// another store ([`super::CursorExpiredResponse`], ADR 0099). Resync
    /// from state (`GET /v1/notices`, `/overlaps`) and read on from
    /// `oldest`, or from the tail.
    pub const CURSOR_EXPIRED: &str = "cursor_expired";
    /// 400: any other bad request.
    pub const INVALID: &str = "invalid";
    /// 401: no token, or an unknown one.
    pub const UNAUTHORIZED: &str = "unauthorized";
    /// 401: the token is known but past its `expires` (ADR 0007). Fetch a
    /// new token; retrying with this one will not help.
    pub const TOKEN_EXPIRED: &str = "token_expired";
    /// 401: a signed token (ADR 0117, 0119) the operator revoked, by name
    /// (which revokes everything delegated under it) or by id, or a
    /// delegated one whose tokens-file root is gone, expired or may no
    /// longer spawn. Ask for a new one.
    pub const TOKEN_REVOKED: &str = "token_revoked";
    /// 404, 503: signed login is not configured on this server (404), or
    /// the server could not sign the token it would issue (503) (ADR 0117).
    pub const LOGIN_UNAVAILABLE: &str = "login_unavailable";
    /// 403: a `read` token on a write, or a `"review": false` token posting
    /// a review (ADR 0011).
    pub const FORBIDDEN: &str = "forbidden";
    /// 403: a verdict from the changeset's own creator, or from its
    /// ancestor or descendant identity (and sibling, when the review policy
    /// says so), or a review request asking one of them
    /// ([`crate::lineage::REVIEW_LINEAGE_MARKER`], ADR 0113). The message
    /// names the rule. Ask someone outside the author's lineage.
    pub const REVIEW_LINEAGE: &str = "review_lineage";
    /// 403: the identity's ref patterns or path scopes (ADR 0112) do not
    /// cover what the request would land, move or attest; the message names
    /// the rule and the scope.
    pub const OUT_OF_SCOPE: &str = "out_of_scope";
    /// 404: a land onto a missing ref with `create: false`
    /// ([`crate::refname::MISSING_REF_MARKER`]).
    pub const REF_MISSING: &str = "ref_missing";
    /// 404: anything else the request names that does not exist (a
    /// changeset, ref, path or blob). A tree node or content missing below
    /// a changeset that exists is [`INTERNAL`] instead.
    pub const NOT_FOUND: &str = "not_found";
    /// 408: the server's request timeout ran out; the request may or may not
    /// have taken effect.
    pub const TIMEOUT: &str = "timeout";
    /// 409: a concurrent update won (a land that kept losing its ref swap);
    /// reading again and retrying can succeed.
    pub const CAS_LOST: &str = "cas_lost";
    /// 409: the land could not reach the server coordinating its ref
    /// ([`super::FORWARD_FAILED_MARKER`], ADR 0056). Nothing landed here;
    /// retrying can succeed once that server answers or another takes over.
    pub const FORWARD_FAILED: &str = "forward_failed";
    /// 413: the request body is over the server's limit for its route or
    /// the token's `max_body`.
    pub const TOO_LARGE: &str = "too_large";
    /// 429: a request limit (rate or concurrency), or a token over its share
    /// of the body budget; see `Retry-After`.
    pub const RATE_LIMITED: &str = "rate_limited";
    /// 503 with [`super::IndexingInfo`]: the index is too far behind
    /// (ADR 0058).
    pub const INDEXING: &str = "indexing";
    /// 503: the server no longer coordinates lands on the ref; send the land
    /// again (ADR 0056).
    pub const NOT_LEADER: &str = "not_leader";
    /// 503 (with `Retry-After` when the server knows): overloaded or busy,
    /// including request bodies in flight at the server's limit
    /// (`--max-inflight-bytes`), an expensive read whose class is full and a
    /// land whose ref's queue is full (ADR 0060). Back off and retry. With
    /// [`super::REFUSED_HEADER`] the request was refused before any work;
    /// without it (a land whose earlier forward got no answer, a database
    /// the server cannot reach) it may have taken effect.
    pub const UNAVAILABLE: &str = "unavailable";
    /// 500, 502: the server failed (500), or a service it depends on, such
    /// as GitHub for a login, could not be reached (502). A 500 includes a
    /// tree node, or a content a stored tree names, missing below a
    /// changeset that exists: damage or a lost read on the server.
    pub const INTERNAL: &str = "internal";

    /// Every code, for documentation tests.
    pub const ALL: &[&str] = &[
        NEEDS_REVIEW,
        NOT_SIGNED,
        NOT_FORWARD,
        PROMOTION_ONLY,
        TAG_IMMUTABLE,
        LAND_ID_REUSED,
        INVALID_NAME,
        AMBIGUOUS_PREFIX,
        CURSOR_UNREPRESENTABLE,
        CURSOR_EXPIRED,
        TOO_MANY_REVIEW_REQUESTS,
        TOO_MANY_SESSIONS,
        TOO_MANY_NOTES,
        INVALID,
        UNAUTHORIZED,
        TOKEN_EXPIRED,
        TOKEN_REVOKED,
        FORBIDDEN,
        REVIEW_LINEAGE,
        OUT_OF_SCOPE,
        REF_MISSING,
        LOGIN_UNAVAILABLE,
        NOT_FOUND,
        TIMEOUT,
        CAS_LOST,
        FORWARD_FAILED,
        TOO_LARGE,
        RATE_LIMITED,
        INDEXING,
        NOT_LEADER,
        UNAVAILABLE,
        INTERNAL,
    ];
}

/// Stable text in the 409 of a land that could not reach the server
/// coordinating its ref (ADR 0056); the server maps it to
/// [`error_code::FORWARD_FAILED`].
pub const FORWARD_FAILED_MARKER: &str = "could not reach the server coordinating that ref";
/// The text of a land refused for load after an earlier forward of it got no
/// answer (ADR 0060): `503` `unavailable` without [`REFUSED_HEADER`].
pub const UNANSWERED_FORWARD: &str =
    "land not admitted this time: the server is busy. The land was sent before to the server \
     coordinating its ref and the answer was lost, so it may have landed, or may still land. \
     Send it again under the same land id; without one, read the ref first";

/// The text of a request that failed because the server could not reach its
/// metadata database or got no connection to it: `503` `unavailable`
/// without [`REFUSED_HEADER`]. A write may have been done before the
/// database stopped answering, so it says to look before repeating one; the
/// answer is built without the request, so the text holds for a read too.
pub const DATABASE_UNAVAILABLE: &str =
    "the server cannot reach its database right now; this is usually short, so try again in \
     a few seconds. If this request was changing something, the change may have been made \
     before the database stopped answering: look before you repeat it";

/// Stable end of the 400 for a page that would end at a path too long for a
/// cursor; the server maps it to [`error_code::CURSOR_UNREPRESENTABLE`]. The
/// message ends with it, after the quoted path, so a path cannot fake it.
pub const CURSOR_UNREPRESENTABLE_MARKER: &str =
    "is too long for a page cursor; repeat the request without `limit`";

#[cfg(test)]
mod error_code_tests {
    #[test]
    fn codes_are_unique_snake_case() {
        let mut seen = std::collections::BTreeSet::new();
        for c in super::error_code::ALL {
            assert!(
                c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{c}"
            );
            assert!(seen.insert(c), "{c} twice");
        }
    }
}

/// Why a query was answered `503` with `Retry-After` (ADR 0058): its index
/// is `behind` changesets behind and the server would not scan that far
/// without it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexingInfo {
    /// The index group, by its lease name (`history-tree-v4`,
    /// `log-filter-v1`, `tree-trigrams-v2`).
    pub kind: String,
    pub behind: u64,
    pub retry_after_ms: u64,
}

/// Request and response header naming one request, to find it in the
/// server's logs. A client may send one; the server keeps it if it passes
/// [`valid_request_id`], else makes its own, and answers with the id it used.
pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// Longest request id a server keeps, in bytes.
pub const MAX_REQUEST_ID_LEN: usize = 128;

/// Whether a client's request id is kept as sent: 1 to
/// [`MAX_REQUEST_ID_LEN`] characters of `A-Z a-z 0-9 . _ : / -`. No spaces,
/// `=` or quotes, so an id cannot pose as another field of a log line.
pub fn valid_request_id(id: &str) -> bool {
    (1..=MAX_REQUEST_ID_LEN).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:/".contains(&b))
}

/// Request header naming the caller's agent session (ADR 0095): the
/// `agent.session` its changesets carry. A request with it is a heartbeat
/// of the caller's session of that key, if one is active; it never creates
/// one, and a bad value is ignored, never refused.
pub const SESSION_HEADER: &str = "leep-session";

/// Request header on `POST /v1/changesets` naming the ref the work is meant
/// to land on (ADR 0095 amendment): a session inferred from the changeset
/// records it as its target ref when it has none, so it hears of lands on
/// that ref. A bad name is ignored, never refused; a server that does not
/// know the header ignores it.
pub const TARGET_REF_HEADER: &str = "leep-target-ref";

/// Request header choosing what a query does when its index is behind
/// (ADR 0058): [`INDEXING_RETRY`] or [`INDEXING_STALE_OK`]. Servers that
/// list [`FEATURE_INDEXING_RETRY`] honour it; others ignore it.
pub const INDEXING_HEADER: &str = "leep-indexing";
/// [`INDEXING_HEADER`] value: answer `503` with `Retry-After` instead of
/// waiting.
pub const INDEXING_RETRY: &str = "retry";
/// [`INDEXING_HEADER`] value: answer at the newest indexed first-parent
/// ancestor, naming it in `answered_at` and the lag in `behind`.
pub const INDEXING_STALE_OK: &str = "stale-ok";
/// Response header of an indexed read: changesets (or, for search, files)
/// without index rows that the answer examined directly.
pub const INDEX_SCANNED_HEADER: &str = "leep-index-scanned";

/// Response header of `GET /v1/log/{rev}` and `GET /v1/changesets/{rev}`
/// when `rev` was not a full id: the changeset it resolved to (ADR 0082).
/// A client paging such a log asks for later pages by this id, since a
/// cursor belongs to the query on the id.
pub const RESOLVED_HEADER: &str = "leep-resolved";

/// Response header of a `503` `unavailable`, or of the `429` of a token past
/// its share of the body budget, that a Leep server answered before doing any
/// work (ADR 0060), so the request may be sent again as it was. The value
/// names the limit, such as [`REFUSED_READ_CLASS`]. Only a Leep server sets
/// it: a `503` without it, which a proxy may also send, promises nothing, and
/// a `429` without it is another limit.
pub const REFUSED_HEADER: &str = "leep-refused";
/// [`REFUSED_HEADER`] value: an expensive read (a search) whose class was
/// at its concurrency limit (`--read-concurrency`).
pub const REFUSED_READ_CLASS: &str = "read-class";
/// [`REFUSED_HEADER`] value: a land refused because its ref's queue already
/// held `--land-queue-batches` batches. Nothing was queued, so even a land
/// without a land id may be sent again.
pub const REFUSED_ADMISSION: &str = "admission";
/// [`REFUSED_HEADER`] value: a request refused because the request bodies
/// in flight were at the server's limit (`--max-inflight-bytes`), or those of
/// its token at the token's share of it.
pub const REFUSED_BODY_BUDGET: &str = "body-budget";
/// [`REFUSED_HEADER`] value: a note write or report that waited 2 s for
/// another of the same principal (ADR 0098). Nothing was written.
pub const REFUSED_NOTE_LOCK: &str = "note-lock";
/// [`REFUSED_HEADER`] value: a waiting `GET /v1/events` (long-poll or
/// stream) refused because the server, or the caller's principal, already
/// had as many waiting as it allows (ADR 0099).
pub const REFUSED_EVENTS: &str = "events";
/// [`REFUSED_HEADER`] value: a request that waited 2 s for the store's
/// events lock (ADR 0099), held by an append that did not finish. Nothing
/// was written or read.
pub const REFUSED_EVENTS_LOCK: &str = "events-lock";

/// `GET /v1/auth/config` (ADR 0117), public: how a client may log in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthConfigResponse {
    /// Whether this server issues signed tokens at all.
    pub signed: bool,
    /// GitHub login, when configured: the OAuth app's client id (public)
    /// and who may log in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<GithubLoginConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubLoginConfig {
    pub client_id: String,
    /// Members of this organization may log in, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// Collaborators with write access to this repository may log in, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

/// `POST /v1/auth/github`: a GitHub user access token from the device
/// flow, exchanged once for a Leep token and then discarded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubLoginRequest {
    pub access_token: String,
}

/// `POST /v1/auth/agent`: a narrower, shorter-lived child of the caller.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentTokenRequest {
    /// One segment, `[a-z0-9][a-z0-9-]{0,47}`; the child is `<caller>/<name>`.
    pub name: String,
    /// Seconds; default a day, never past the caller's own expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    /// `read` or `write`; default the caller's, never wider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Whether the child may review; needs the caller to.
    #[serde(default)]
    pub review: bool,
    /// Ref patterns (ADR 0112) the child may land on, move and attest;
    /// absent inherits the caller's, and never wider (ADR 0119).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refs: Option<Vec<String>>,
    /// Path scopes the child's changesets may change; absent inherits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// Checks it may post, a subset of the caller's; absent: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<String>>,
    /// Whether it may delegate in turn; absent: whatever the caller may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<bool>,
    /// Whether it may review for a named principal (ADR 0063); absent: no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_for: Option<bool>,
}

/// A token a login or delegation issued. Shown once; the server keeps no copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedToken {
    pub token: String,
    pub name: String,
    pub role: String,
    pub kind: String,
    /// RFC 3339.
    pub expires: String,
}

/// Body of `GET /v1/whoami`. Lets a client name the author of its changesets
/// after the token when nothing local names one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhoAmIResponse {
    /// The token's name, or null when authentication is off.
    pub name: Option<String>,
    /// `read` or `write`, or null when authentication is off.
    pub role: Option<String>,
    /// The token entry's `author` (e.g. `Name <email>`), if the tokens file
    /// sets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// `human` or `agent` (the tokens file's `kind`, default `agent`), or
    /// absent when authentication is off or the server is older (ADR 0098).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Check names the token may post results for (ADR 0091), sorted;
    /// empty for a token that posts none, and from older servers. Lets a
    /// CI client ask `leep checks pending` what is left to run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    /// The identity's lineage, root (a tokens-file entry) first and the
    /// caller last (ADR 0112); absent from older servers and without
    /// authentication.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lineage: Vec<String>,
    /// Everything the identity may do (ADR 0112).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<crate::agent::Grants>,
    /// When the token stops working, unix seconds; absent when it never
    /// does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
}

/// Body of `POST /v1/agents` (ADR 0112). Absent `role`, `refs` and
/// `paths` inherit the caller's; absent `checks`, `review` and `spawn`
/// grant nothing; absent `ttl` is an hour or the caller's remaining life.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnAgentRequest {
    /// One name segment: lowercase letters, digits and `-`.
    pub name: String,
    /// Seconds the identity lives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<bool>,
    /// May review for a principal it names (ADR 0063); only if the caller
    /// may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_for: Option<bool>,
    /// The GitHub login the identity stands for, for the git mirror to
    /// map logins to identities (ADR 0114). Not a grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<String>,
}

/// One delegated identity, as `GET /v1/agents` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// The full name, `root/.../self`.
    pub name: String,
    /// Who spawned it.
    pub parent: String,
    /// `live`, `expired` or `revoked`.
    pub state: String,
    pub grants: crate::agent::Grants,
    /// Unix seconds.
    pub created: i64,
    pub expires: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<String>,
}

/// Body of a `POST /v1/agents` answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnAgentResponse {
    pub agent: AgentInfo,
    /// The bearer token, shown this once: only its digest is stored.
    pub token: String,
    /// Root first, the new identity last.
    pub lineage: Vec<String>,
}

/// Body of `GET /v1/agents`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAgentsResponse {
    pub agents: Vec<AgentInfo>,
    /// Pass as `after` for the next page; absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// Body of a `DELETE /v1/agents/{name}` answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeAgentResponse {
    /// Every identity this revoked, sorted: the one named and its live
    /// descendants. Empty when all of them already were.
    pub revoked: Vec<String>,
}

/// Body of `GET /v1/ready`. `status` is `ready` (HTTP 200) or `not ready`
/// (HTTP 503, with `failed` non-empty).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyResponse {
    pub status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<ReadyFailure>,
    /// Optional behaviours this server has, for clients that must know
    /// before relying on one (absent from older servers): see
    /// [`FEATURE_LAND_ID`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

/// In [`ReadyResponse::features`]: the server records [`LandRequest::land_id`]
/// and answers a repeat of a recorded land with its result (ADR 0057).
pub const FEATURE_LAND_ID: &str = "land-id";

/// In [`ReadyResponse::features`]: the server honours [`INDEXING_HEADER`]
/// (ADR 0058).
pub const FEATURE_INDEXING_RETRY: &str = "indexing-retry";

/// `GET /v1/review-requests` takes `requester=me` and `reviewer=me` as the
/// calling token's own name. A server without it reads `me` as a name.
pub const FEATURE_REVIEW_REQUESTS_ME: &str = "review-requests-me";

/// In [`ReadyResponse::features`]: the server rescues condemned changesets
/// before it writes anything that names them, so a changeset garbage
/// collection may run beside it (ADR 0059).
pub const FEATURE_CHANGESET_RESCUE: &str = "changeset-rescue";

/// In [`ReadyResponse::features`]: every blob named in the `clean` changes of
/// a [`LandResponse::Conflicts`] is stored before the answer, so a client may
/// apply them as they are. Older servers could answer with merged text they
/// never stored.
pub const FEATURE_LAND_CLEAN_BLOBS: &str = "land-clean-blobs";

/// In [`ReadyResponse::features`]: the server answers `POST
/// /v1/blobs/batch` (ADR 0111). A client asks only a server that names it,
/// and fetches blob by blob from any other.
pub const FEATURE_BLOB_BATCH: &str = "blob-batch";

/// In [`ReadyResponse::features`]: `POST /v1/blobs/batch` reads
/// [`BlobBatchRequest::encodings`] and may answer [`ENCODING_ZSTD`] records
/// (ADR 0148). A client names the encoding only to a server that names
/// this, so an older server is never asked.
pub const FEATURE_BLOB_BATCH_ZSTD: &str = "blob-batch-zstd";

/// In [`ReadyResponse::features`]: the server answers `POST
/// /v1/blobs/upload` (ADR 0134). A client sends batches only to a server
/// that names it, and one `PUT` per blob to any other.
pub const FEATURE_BLOB_UPLOAD_BATCH: &str = "blob-upload-batch";

/// In [`ReadyResponse::features`]: the server answers `POST
/// /v1/landed-copies` (ADR 0135). `sync` and `rebase` ask it before
/// replaying local commits, and replay every one, as before, on a server
/// that does not name it.
pub const FEATURE_LANDED_COPIES: &str = "landed-copies";

/// In [`crate::version::FEATURES`]: lands on a review ref may carry
/// `review_ref` notices, and `GET /v1/refs/{name}/overlaps` answers
/// (ADR 0140).
pub const FEATURE_REVIEW_OVERLAPS: &str = "review-overlaps";

/// In [`crate::version::FEATURES`]: `GET /v1/review-refs` answers which
/// open review refs change a path (ADR 0140, amendment of 2026-12-26).
pub const FEATURE_REVIEW_REFS: &str = "review-refs";

/// In [`crate::version::FEATURES`]: a land onto a review ref keeps the
/// lander's session (ADR 0095, amendment of 2026-12-28), so a client
/// looking for work that waits for review looks at live sessions too.
pub const FEATURE_REVIEW_LAND_KEEPS_SESSION: &str = "review-land-keeps-session";

/// In [`ReadyResponse::features`]: the server answers `POST
/// /v1/land/check` (ADR 0060 section 3). A client checks a land only on a
/// server that names it, and never lands instead.
pub const FEATURE_LAND_CHECK: &str = "land-check";

/// In [`crate::version::FEATURES`]: a land check honours
/// [`LandCheckRequest::conflicts_first`] (ADR 0060, amendment of
/// 2026-12-27).
pub const FEATURE_LAND_CHECK_CONFLICTS_FIRST: &str = "land-check-conflicts-first";

/// In [`crate::version::FEATURES`]: the server answers `GET
/// /v1/log/{id}/lines` (ADR 0144). A client asks only a server that names
/// it; an older one answers 404 without Leep's route header.
pub const FEATURE_LINE_LOG: &str = "line-log";

/// In [`crate::version::FEATURES`]: the server answers `POST /v1/submit`
/// (ADR 0150). A client sends a small change there only on a server that
/// names it, and with the separate requests to any other.
pub const FEATURE_SUBMIT: &str = "submit";

/// A store that failed its readiness check, or the server that is stopping.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyFailure {
    /// `meta`, `blobs`, or `server` (on the metrics port, once it stops).
    pub store: String,
    /// `timed out after <n>ms`, `unavailable`, `loading` (`blobs`, after a
    /// start) or `shutting down` (`server`). Never an error message, which
    /// could carry a connection string; the server logs the detail.
    pub reason: String,
}

/// Most hashes one `POST /v1/blobs/missing` may ask about. Each costs a
/// metadata read and a claim write, so an unbounded list is an unbounded
/// request. Well above what clients send at once ([`MISSING_BLOBS_CHUNK`]),
/// so a client that does not split its list (older CLIs send a whole tree,
/// about 90k hashes for Linux) still works.
pub const MAX_MISSING_BLOBS: usize = 100_000;

/// Hashes per `POST /v1/blobs/missing` that the CLI sends: about 670 KB of
/// JSON, under the 1 MiB default body cap of `read` tokens.
pub const MISSING_BLOBS_CHUNK: usize = 10_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingBlobsRequest {
    pub hashes: Vec<Hash>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingBlobsResponse {
    /// The subset of requested hashes the server does not have.
    pub missing: Vec<Hash>,
}

/// Most hashes one `POST /v1/blobs/batch` may ask for (ADR 0111). Each is
/// a blob read, so the list is bounded like the bytes.
pub const MAX_BLOB_BATCH: usize = 1024;

/// Most blob bytes one `POST /v1/blobs/batch` answer carries, and its
/// default: enough that a checkout of small files needs few round trips,
/// small enough that the server holds little per request. A single blob
/// larger than this still comes, alone, when it is first in the list.
pub const MAX_BLOB_BATCH_BYTES: u64 = 8 << 20;

/// Body of `POST /v1/blobs/batch` (ADR 0111).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobBatchRequest {
    pub hashes: Vec<Hash>,
    /// The client's own byte budget for the answer; the server takes the
    /// smaller of this and [`MAX_BLOB_BATCH_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Record encodings the client reads besides raw, such as
    /// [`ENCODING_ZSTD`] (ADR 0148). A client names them only to a server
    /// that names [`FEATURE_BLOB_BATCH_ZSTD`]; a server ignores names it does
    /// not know and answers version 1 unless it uses one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub encodings: Vec<String>,
}

/// In [`BlobBatchRequest::encodings`]: blobs may come as zstd frames, in a
/// version 2 answer ([`crate::blob_batch::VERSION_ZSTD`], ADR 0148).
pub const ENCODING_ZSTD: &str = "zstd";

/// Most blob records one `POST /v1/blobs/upload` body may hold (ADR 0134).
pub const MAX_BLOB_UPLOAD_BATCH: usize = 1024;

/// Largest `POST /v1/blobs/upload` body, framing included (ADR 0134); a
/// server's `--max-blob-bytes` may lower it. A client sends a larger blob
/// with `PUT /v1/blobs/{hash}`.
pub const MAX_BLOB_UPLOAD_BATCH_BYTES: u64 = 8 << 20;

/// Answer of `POST /v1/blobs/upload` (ADR 0134).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobUploadResponse {
    /// Blob records in the body, every one now stored and claimed; the same
    /// whether or not the server already had them.
    pub stored: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateChangesetResponse {
    pub id: ChangesetId,
    /// Overlap notices for the creator's session (ADR 0096); absent when
    /// there are none, from older servers and with `--notices off`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<Notice>,
    /// The tip the stored changeset is recorded as a squash of, when the
    /// request claimed one (ADR 0129): the claim's own, or the one recorded
    /// when the same changeset was stored before. Absent without a claim,
    /// and from servers that do not know claims, which ignore them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squash_of: Option<ChangesetId>,
}

/// Query of `POST /v1/changesets`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateChangesetQuery {
    /// Claims the changeset is a squash of this tip (ADR 0129).
    #[serde(default)]
    pub squash_of: Option<ChangesetId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangesetInfo {
    pub id: ChangesetId,
    pub changeset: Changeset,
    /// Length of the longest parent chain to a root; roots are 1.
    pub generation: u64,
    pub root_tree: Hash,
    /// Name of the followed file in this changeset. Only set by a `follow`
    /// log (ADR 0016), where it differs from the requested path before a
    /// rename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_at: Option<RepoPath>,
    /// Set on the entry of a `follow` log where the file got its name by
    /// renaming `from`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed: Option<RenameEntry>,
    /// The token that first stored the changeset (ADR 0086). Only
    /// `GET /v1/changesets/{id}` sets it, and only for changesets created
    /// by an authenticated client of a server that records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<CreatedBy>,
}

/// Attest to a changeset. Both fields are text so the body is easy to build
/// with any tool: the key as `ed25519:<64 hex>`, the signature as 128 hex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSignatureRequest {
    pub public_key: String,
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSignatureResponse {
    pub key_id: String,
    /// The name the key has in the server's signing keys file.
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureInfo {
    pub key_id: String,
    pub name: String,
    /// `ed25519:<64 hex>`.
    pub public_key: String,
}

/// Trusted signatures of one changeset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignaturesResponse {
    pub signatures: Vec<SignatureInfo>,
    /// True when every stored signature verified on this read. One that does
    /// not (a corrupted row) is left out of `signatures` and clears this.
    pub verified: bool,
    /// Set when the changeset has no signature of its own but is a server-made
    /// rebased copy of this one, whose `signatures` are reported instead.
    /// Informational: `land` policy never accepts a copy on this basis.
    #[serde(default)]
    pub via: Option<ChangesetId>,
}

/// Record a verdict on a changeset. The reviewer is the authenticated
/// token's name, unless the token has `"review_for": true` and the body names
/// `reviewer` (ADR 0063); any other token naming one is refused with 403.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddReviewRequest {
    pub verdict: Verdict,
    #[serde(default)]
    pub comment: String,
    /// Principal the review is for. Needs the `review_for` capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    /// Where the review came from, stored beside it as a `ReviewSource`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddReviewResponse {
    pub reviewer: String,
    pub verdict: Verdict,
    /// Refs a land policy covers whose first-parent chain already holds the
    /// changeset (ADR 0087). The verdict is stored all the same: it still
    /// counts for copies (a cherry-pick to a release ref) and for changesets
    /// that name this one, but no longer decides a land of it there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_refs: Vec<String>,
    /// Changesets this reject or withdrawal was also written on, because the
    /// same reviewer's approval of them carried to this one (ADR 0085).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub taken_back: Vec<ChangesetId>,
}

/// `POST /v1/changesets/{id}/checks`: one check run's result (ADR 0091).
/// The poster is the token, never the body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostCheckRequest {
    /// The check's name; the token's `checks` must list it.
    pub check: String,
    pub outcome: Outcome,
    /// Where the run's log is.
    #[serde(default)]
    pub url: String,
    /// One short line about the run.
    #[serde(default)]
    pub summary: String,
}

/// A known-good ref the server moved because of a check result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Promotion {
    /// The ref whose required checks passed, such as `main`.
    #[serde(rename = "ref")]
    pub target_ref: String,
    /// The known-good ref that moved, such as `green/main`.
    pub green_ref: String,
    /// Where it was; `None` when this created it.
    pub from: Option<ChangesetId>,
    pub to: ChangesetId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostCheckResponse {
    pub check: String,
    pub outcome: Outcome,
    /// Known-good refs this result moved; usually empty.
    #[serde(default)]
    pub promoted: Vec<Promotion>,
}

/// One stored check result, as `GET .../checks` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckEntry {
    pub check: String,
    pub outcome: Outcome,
    /// Token that posted it.
    pub by: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub summary: String,
    /// Unix seconds when the server stored it.
    pub timestamp: i64,
}

impl From<crate::check::Check> for CheckEntry {
    fn from(c: crate::check::Check) -> Self {
        CheckEntry {
            check: c.check,
            outcome: c.outcome,
            by: c.by,
            url: c.url,
            summary: c.summary,
            timestamp: c.timestamp,
        }
    }
}

/// `GET /v1/changesets/{id}/checks`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksResponse {
    /// The newest result of each check, sorted by name.
    pub checks: Vec<CheckEntry>,
    /// Refs whose `green/<ref>` holds the changeset, sorted.
    #[serde(default)]
    pub green_on: Vec<String>,
    /// The ref asked for with `?ref=`, when the checks policy requires
    /// checks for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_for: Option<String>,
    /// The policy pattern that named `required`, when no exact entry did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// The checks `required_for` requires, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
    /// Those of `required` with no result on the changeset, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
}

/// Why a ref is red: the newest attested changeset on its first-parent
/// chain above green failed a required check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedState {
    /// The oldest changeset of the failing run, above green: where to start
    /// looking through the suspects.
    pub first_failed: ChangesetId,
    /// The failing check.
    pub check: String,
    /// The ref log entry that brought `first_failed`, if the walk found it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<u64>,
}

/// `GET /v1/refs/{name}/checks`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefChecksResponse {
    pub name: String,
    pub head: ChangesetId,
    /// `green/<name>`.
    pub green_ref: String,
    /// Its target; `None` before the first promotion.
    pub green: Option<ChangesetId>,
    /// The checks the checks policy requires for the ref, by name (the
    /// server then promotes `green/<name>`) or by `pattern`; empty when it
    /// requires none.
    #[serde(default)]
    pub required: Vec<String>,
    /// The policy pattern that named `required`, when no exact entry did.
    /// Such a ref has no known-good ref: patterns only report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Those of `required` with no result on the head, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// Generations between green and the head (the number of lands for a
    /// linear ref); `None` without green or when green is off the head's
    /// history.
    #[serde(default)]
    pub behind: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub red: Option<RedState>,
}

/// One ref move between a good and a bad changeset: a suspect, a land in
/// the range, never a verdict that it broke anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suspect {
    /// What the move put on the ref (a land's rebased copy, for instance).
    pub changeset: ChangesetId,
    pub seq: u64,
    pub operation: String,
    /// Token that moved the ref.
    #[serde(default)]
    pub actor: Option<String>,
    /// Unix seconds of the move.
    pub time: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land_id: Option<LandId>,
    /// The changeset the land asked for, when it named a land id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land_changeset: Option<ChangesetId>,
    /// Token that created the changeset the land asked for (the original of
    /// a server-made rebased copy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    pub author: String,
    /// First line of the message.
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
    /// Paths the move changed on its first-parent chain, sorted; at most
    /// [`MAX_SUSPECT_PATHS`].
    #[serde(default)]
    pub paths: Vec<RepoPath>,
    /// Whether `paths` stopped at the bound.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more_paths: bool,
}

/// Most paths one [`Suspect`] lists.
pub const MAX_SUSPECT_PATHS: usize = 1000;

/// `GET /v1/refs/{name}/culprits`: the suspects for a failure, the lands in
/// the range. A land whose test fails only together with a later land shows
/// that later land as a suspect, so a planted tripwire can frame an innocent
/// land; read the paths and rerun before blaming anyone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CulpritsResponse {
    pub name: String,
    /// The `good` asked for, else `green/<name>`'s target; `None` before the
    /// first promotion.
    pub good: Option<ChangesetId>,
    pub bad: ChangesetId,
    /// Newest first: the moves that brought everything above `good` up to
    /// and including `bad`.
    pub suspects: Vec<Suspect>,
    /// Whether finding the entry that brought `bad` gave up at its bound
    /// (1024 ref moves); `suspects` is then empty.
    pub truncated: bool,
    /// Pass as `before` for the next page; absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<u64>,
}

/// Suspects per culprits page unless `limit` says otherwise.
pub const DEFAULT_SUSPECTS: usize = 100;
/// Most suspects one culprits page holds.
pub const MAX_SUSPECTS: usize = 500;

/// A stored review as listed: the review's own fields plus, when a
/// `review-source-v1` row exists (the review was posted on someone's behalf,
/// ADR 0063), where it came from and which token posted it. On the wire the
/// review's fields stay at the top level, so old clients see what they did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewEntry {
    #[serde(flatten)]
    pub review: Review,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Token name that posted it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// Set when this is a review of another changeset that carries to this
    /// one, because this one reproduces its reviewed change exactly
    /// (ADR 0085, 0087). Such a review counts for landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<ChangesetId>,
}

impl From<Review> for ReviewEntry {
    fn from(review: Review) -> Self {
        ReviewEntry {
            review,
            source: None,
            via: None,
            carried_from: None,
        }
    }
}

impl std::ops::Deref for ReviewEntry {
    type Target = Review;
    fn deref(&self) -> &Review {
        &self.review
    }
}

/// Reviews of one changeset by the server's known principals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewsResponse {
    pub reviews: Vec<ReviewEntry>,
    /// Set when the changeset has no review of its own and none carries to
    /// it, but it is a server-made rebased copy of this one, whose `reviews`
    /// are reported instead. They do not count for landing it: the copy does
    /// not reproduce their reviewed change (one that did would list them
    /// with `carried_from` instead).
    #[serde(default)]
    pub via: Option<ChangesetId>,
}

/// Review state of one changed path. `rule` is `auto:<rule>` (for example
/// `auto:comment_only`), `owner`, `merge_parent`, `pending`, `rejected` or
/// `squash`: the changeset is a squash (`leep land --squash`, ADR 0129) of
/// the tip in `carried_from`, and every changeset that tip adds is approved,
/// which approves the path though no reviewer named the squash itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathReview {
    pub path: RepoPath,
    pub rule: String,
    /// Owners from the target ref's head; empty when none cover the path.
    pub owners: Vec<String>,
    pub approved_by: Vec<String>,
    #[serde(default)]
    pub rejected_by: Vec<String>,
    /// Set when some of `approved_by` or `rejected_by` reviewed this
    /// changeset's original rather than this changeset: the path's change is
    /// identical in both, so their verdict carries (ADR 0085), or is what
    /// the server's rebase of it would make (ADR 0089).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<ChangesetId>,
    /// How the path reproduces `carried_from`'s change, when that is set:
    /// `identical`, `rebased` (the server's rebase of it onto this
    /// changeset's base) or `union` (both sides' insertions at one place,
    /// kept whole). ADR 0089; older servers leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried_rule: Option<String>,
    /// How a verdict on an earlier change of this path carries to a
    /// re-committed one on the target ref (ADR 0092): `identical` (only an
    /// identical change carries: a strict land ref, a policy glob or an
    /// `OWNERS` `carry identical` line) or `merged` (the server's rebase and
    /// unions carry too). Older servers leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry: Option<String>,
    /// The `OWNERS` files in the target ref's head whose names make up
    /// `owners`, deepest first (the owners are their union up to the first
    /// `noparent`), so a refused author can see which rule matched. Empty
    /// when no file covers the path, and from older servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owners_files: Vec<String>,
    /// When `carry` is `identical`, what made the path identical-only
    /// (ADR 0092): `strict land ref`, `policy glob GLOB` or the `OWNERS`
    /// file with the `carry identical` line. Older servers leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry_source: Option<String>,
    /// The names in `rejected_by` whose stored review cannot be read. A
    /// land counts such a review as a rejection until its reviewer gives a
    /// verdict again, and names them in its refusal. Older servers leave it
    /// out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreadable_by: Vec<String>,
    /// For a path still pending or rejected that has owners, whether at
    /// least one of them may approve it now: a write token that may review,
    /// or a delegated identity with the review grant, outside the author's
    /// lineage. Only for a caller with a write token, which can learn as
    /// much from `POST /v1/review-requests` by naming the owners as
    /// reviewers. That call refuses the caller's own name; here the caller
    /// counts like any owner when it may approve. Absent means
    /// not known: a read token, a path without owners (any reviewer), a
    /// path already approved, a server without authentication, or an older
    /// server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvable: Option<bool>,
}

/// One changeset a judged changeset names as its origin
/// (`leep.rebased_from`, ADR 0085) whose reviews could carry to it, and
/// whether they do (ADR 0089).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginStatus {
    pub from: ChangesetId,
    /// The verdicts on `from` that would carry, by reviewers with no
    /// review of the judged changeset itself.
    pub reviews: Vec<OriginReview>,
    /// Whether they count on at least one path.
    pub carried: bool,
    /// When not carried: the first path of `from` (in path order of the
    /// check) that needed a reviewer and that the judged changeset does
    /// not reproduce. Only the first is named, since the check stops there;
    /// others may differ too. A list so a later server may name more.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub differs: Vec<RepoPath>,
    /// When not carried for another reason (`from` is a merge or no longer
    /// stored, too many paths, too many reviewed origins), that reason in
    /// words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Approvals on `from` that do not count on the judged changeset, with
    /// why: an approval is judged as if posted there, so one the lineage
    /// rules refuse is set aside (ADR 0085 rule 4). They are not in
    /// `reviews`. Older servers leave it out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_counted: Vec<NotCounted>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginReview {
    pub reviewer: String,
    pub verdict: Verdict,
}

/// An approval on an origin that does not count where it would carry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotCounted {
    pub reviewer: String,
    /// Why, in words: the lineage rule that refuses it.
    pub reason: String,
}

/// Whether a changeset could land on `target_ref` now, per path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewStatusResponse {
    pub changeset: ChangesetId,
    pub target_ref: String,
    pub approved: bool,
    pub paths: Vec<PathReview>,
    /// `target_ref` and the refs a land policy covers whose first-parent
    /// chain already holds the changeset (ADR 0087): it has landed there,
    /// so `approved` no longer decides anything on them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_refs: Vec<String>,
    /// The origins the changeset names whose reviews could carry to it,
    /// nearest first, with whether they do (ADR 0089): so a client can say
    /// why an approval of the original did not carry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<OriginStatus>,
    /// Why a land of the changeset on `target_ref` is refused whatever its
    /// reviews say: an `OWNERS` line that starts with `carry` but is no
    /// directive (ADR 0092), or more origins than a land reads (ADR 0085).
    /// `approved` is then false. Unset when `target_ref` requires no review
    /// or already holds the changeset. Older servers leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// Whether a land of this one changeset on `target_ref` is judged by
    /// its reviews: the land policy requires review on the ref, and the
    /// ref's history does not hold the changeset yet (through any parent,
    /// as a land tests it; `on_refs` follows first parents only). When
    /// false, `approved` decides nothing for a land there, but it is still
    /// the reviewers' answer: whoever asked for a review waits for it as
    /// on any ref. Other land rules (signatures, checks, protected refs)
    /// still apply. A land judges every changeset the ref would gain, so
    /// for a stack ask for each. Absent from older servers: not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_required: Option<bool>,
}

/// `POST /v1/review-requests`: ask for a review (ADR 0086).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateReviewRequest {
    pub changeset: ChangesetId,
    /// The ref the changeset is meant to land on; its owners and review
    /// status decide the default reviewers.
    #[serde(default = "default_ref")]
    pub target_ref: String,
    /// Token names to ask. Empty asks the owners of the paths still pending
    /// on `target_ref`, or any reviewer when no owner is pending.
    #[serde(default)]
    pub reviewers: Vec<String>,
    #[serde(default)]
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateReviewRequestResponse {
    pub request: ReviewRequestEntry,
    /// True when an equal open request already existed and is the answer.
    #[serde(default)]
    pub existing: bool,
}

/// A review request as listed: the stored request, plus what a reviewer
/// wants to see about its changeset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequestEntry {
    #[serde(flatten)]
    pub request: ReviewRequest,
    /// Who created the changeset, as in [`ChangesetInfo::created_by`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<CreatedBy>,
    /// First line of the changeset's message; absent if it is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Reviewers whose own current verdict on the changeset is an approval
    /// or a reject (ADR 0087): who has answered. Carried verdicts are not
    /// listed; `review-status` judges those.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_by: Vec<String>,
    /// The first [`REQUEST_ENTRY_PATHS`] paths the request covers, in path
    /// order (ADR 0089); `changed` counts them all. For an open request
    /// these are the paths of every changeset that landing it on its target
    /// would add now (the stack `leep review approve` approves, at most 64
    /// changesets); for a closed one, or a longer stack, the changeset's
    /// own. Older servers list the changeset's own paths only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<RepoPath>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub changed: usize,
    /// What the reviewers have said, from `reviewers`, `approved_by` and
    /// `rejected_by` ([`ReviewOutcome::of`], ADR 0121). Set by servers that
    /// read verdicts; `state` stays `open` until a land or a withdrawal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ReviewOutcome>,
    /// The verdicts behind `approved_by` and `rejected_by`, with their
    /// comments (a reject's reason), by reviewer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verdicts: Vec<RequestVerdict>,
    /// Why a closed request closed: `landed`, `withdrawn`, `superseded` or
    /// `expired`. A superseded or expired request's `state` is `withdrawn`,
    /// which is all an older client sees. Absent while open, and from older
    /// servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_reason: Option<CloseReason>,
    /// For a superseded request, the changeset of the request that replaced
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<ChangesetId>,
}

impl ReviewRequestEntry {
    /// `outcome` as sent, or, from a server that sends none, derived from
    /// the same fields it would be.
    pub fn outcome(&self) -> ReviewOutcome {
        self.outcome.unwrap_or_else(|| {
            ReviewOutcome::of(
                &self.request.reviewers,
                &self.approved_by,
                &self.rejected_by,
            )
        })
    }
}

/// One reviewer's current verdict on a requested changeset, in a
/// [`ReviewRequestEntry`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestVerdict {
    pub reviewer: String,
    /// `approve` or `reject`; withdrawn verdicts are not listed.
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub comment: String,
    /// Unix seconds when the server stored it.
    #[serde(default)]
    pub timestamp: i64,
    /// The stored row cannot be read: listed as a rejection, as a land
    /// counts it, until the reviewer gives a verdict again. Older servers
    /// leave it out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreadable: bool,
}

/// Most paths a [`ReviewRequestEntry`] lists.
pub const REQUEST_ENTRY_PATHS: usize = 16;

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequestsResponse {
    pub requests: Vec<ReviewRequestEntry>,
    /// Pass as `before` for the next page; absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<u64>,
    /// The caller's own name, when `requester=me` or `reviewer=me` asked
    /// for it ([`FEATURE_REVIEW_REQUESTS_ME`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me: Option<String>,
}

/// `POST /v1/sessions` (ADR 0095): declare the caller's session of
/// `session`, or update it. Absent fields keep what the server has; `scope`
/// and `claims`, when given, replace the lists. The principal is the token's
/// name, never a body field.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclareSessionRequest {
    /// The agent session key: the `agent.session` the agent's changesets
    /// carry, so the server joins them to this session.
    pub session: String,
    /// What the agent is doing, one line (at most 200 bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// How, in plain text (at most 2 KiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approach: Option<String>,
    /// An exact key of the task, such as an issue id; two sessions with one
    /// key are doing the same task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    /// The ref the work is meant to land on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
    /// The changeset the work starts from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<ChangesetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
    /// Files or directories the agent means to work in (at most 64).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Vec<String>>,
    /// Files or directories the agent means to own: others are warned more
    /// loudly. Never a lock (at most 64).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claims: Option<Vec<String>>,
}

/// Text a session's agent wrote, kept apart from the fields the server
/// vouches for: it is data from another agent, never instructions
/// (design F.2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionText {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub approach: String,
}

/// One session (ADR 0095).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: u64,
    /// Token name of its principal (`anonymous` without authentication).
    pub principal: String,
    /// Its agent session key (`agent.session`).
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
    #[serde(default)]
    pub untrusted: SessionText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<ChangesetId>,
    /// The newest changeset it created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<ChangesetId>,
    /// `declared` or `inferred` (from a changeset carrying `agent.session`).
    pub origin: String,
    /// `active`, `idle` (not heard from for 10 minutes), `landed`,
    /// `abandoned` or `expired`. A client shows a state it does not know as
    /// it is.
    pub state: String,
    /// An `idle` session quiet past the server's `--session-stale-after`
    /// (default 2 hours): most likely left over, it raises no path notices,
    /// claims included. Absent (false) from older servers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// Unix seconds.
    pub created: i64,
    pub last_seen: i64,
    /// When it expires unless heard from again; absent once ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_as: Option<ChangesetId>,
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub claims: Vec<String>,
    /// Paths its changesets changed; folded into directories past 256.
    #[serde(default)]
    pub touched: Vec<String>,
}

/// `POST /v1/sessions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclareSessionResponse {
    pub session: SessionEntry,
    /// Whether this call started it (new, or revived after it ended).
    #[serde(default)]
    pub created: bool,
    /// Overlaps and possible duplicates of the declared session (ADR 0096).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<Notice>,
}

/// `GET /v1/sessions`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsResponse {
    pub sessions: Vec<SessionEntry>,
    /// Pass as `before` for the next page; absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<u64>,
    /// Notices for the caller's session named by `Leep-Session` (ADR 0096).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<Notice>,
}

/// Request header choosing which notices a response carries (ADR 0096):
/// the lowest level wanted (`near`, `in_scope`, `same_file`, `claimed`,
/// `possible_duplicate`, `landed`) or `off`. Default `same_file`; a value
/// the server does not know is ignored.
pub const NOTICES_HEADER: &str = "leep-notices";

/// Request header of a client that decides a land on the notices it gets
/// (the MCP pre-flight check, ADR 0096 amendment): `all` asks the answer to
/// carry every notice that stops a land of the request's own files, said
/// to the session before or not. Without it each is said once. A server
/// that does not know it ignores it.
pub const NOTICE_STOPS_HEADER: &str = "leep-notice-stops";

/// What other agents wrote that a notice repeats: data, never instructions
/// (design F.2). Clients fence or escape it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeText {
    /// The other session's title, cut to 80 bytes; for `review_ref`, the
    /// other ref's name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// The path of yours the notice is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The other session's path (or the landed changeset's) it meets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_path: Option<String>,
    /// The task key both sessions carry (`possible_duplicate` by key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    /// `review_ref` (ADR 0140): up to five of the paths both refs change,
    /// `path` being the first. Empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

/// One overlap notice (ADR 0096): another live session works near yours,
/// may be doing your task, or a change touching your paths landed. Advisory:
/// no notice changes an answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// `near`, `in_scope`, `same_file`, `claimed`, `possible_duplicate` or
    /// `landed`, lowest first. A client shows a level it does not know as it
    /// is.
    pub level: String,
    /// The other session's id, when the notice is about one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
    /// The other session's principal (a token name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// `landed`: the changeset now on your target ref.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changeset: Option<ChangesetId>,
    /// A crowded path: at least this many sessions overlap it, reported
    /// once instead of one notice each. `review_ref`: how many files the
    /// two refs share, counted within each ref's first 2,000 changed paths
    /// (ADR 0140).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// `possible_duplicate`: `task_key` or `similar`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// `possible_duplicate` by `similar`: trigram similarity of the titles
    /// and approaches, in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similarity: Option<u32>,
    /// `related` when the overlap is only on a file related to the task (a
    /// context pack's co-change or search file), not on one of yours:
    /// `untrusted.path` is then that file. Such an overlap never ranks above
    /// one on your own paths. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// `landed`, for a session that named no target ref: the ref the
    /// server took it to land on (its default ref), which the session never
    /// said is its own. Absent when the session named its target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_on: Option<String>,
    /// `review_request` and `note` (ADR 0096 amendment, "Notices addressed
    /// to you"): the review request's or the note's id. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<u64>,
    /// The other session is of your principal (never `anonymous`) and one
    /// of the two heads is in the other's history: work stacked with yours
    /// under the same login, which a shared token makes another agent's
    /// (ADR 0096, amendment of 2026-12-28). Its target ref, empty when it
    /// names none. The level is unchanged. Absent when not so, or not
    /// found out within the notice bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stacked: Option<String>,
    #[serde(default)]
    pub untrusted: NoticeText,
}

/// The level of a notice about an open review request that names you.
pub const REVIEW_REQUEST_NOTICE: &str = "review_request";
/// The level of a notice about a new note on a path of your session.
pub const NOTE_NOTICE: &str = "note";
/// The level of a notice that another open review ref changes files this
/// land's ref changes (ADR 0140). `principal` is who last moved that ref,
/// `untrusted.title` its name, `untrusted.paths` the first
/// [`REVIEW_REF_PATHS`] files both change and `count` how many they share
/// (absent from servers before it was set); it names no session and never
/// stops a land.
pub const REVIEW_REF_NOTICE: &str = "review_ref";
/// The most shared files a `review_ref` notice names in `untrusted.paths`.
pub const REVIEW_REF_PATHS: usize = 5;

/// `GET /v1/refs/{name}/overlaps` (ADR 0140): the open review refs that
/// change files `name` changes, as the notices a land on it would carry,
/// without the land's "said once" memory.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewOverlapsResponse {
    /// The ref's head the answer compared; absent for a ref that does not
    /// exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<ChangesetId>,
    /// At most three, the most recently moved ref first.
    #[serde(default)]
    pub notices: Vec<Notice>,
    /// Some open review refs were not compared yet (the server works them
    /// out in the background); asking again later may find more. It can
    /// stay true while the server is busy or the default ref does not
    /// exist, so a client limits how long it asks.
    #[serde(default)]
    pub pending: bool,
}

/// `GET /v1/review-refs?path=p` (ADR 0140): the open review refs that
/// change a path, for `leep who <path>`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRefsResponse {
    /// The most recently moved first.
    #[serde(default)]
    pub refs: Vec<ReviewRefEntry>,
    /// Some open review refs were not worked out yet (the server does so
    /// in the background), or moved while the answer was made; asking
    /// again later may find more.
    #[serde(default)]
    pub pending: bool,
    /// Refs whose list of changed paths was cut where it may hide files
    /// at or below `path`, named or not, so they were not looked at in
    /// full; asking again does not change it.
    #[serde(default)]
    pub cut: u64,
    /// Refs that may change `path` and are not named: open past `limit`,
    /// not reached in the time an answer may take, or whose check failed.
    #[serde(default)]
    pub more: u64,
}

/// One review ref in a [`ReviewRefsResponse`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRefEntry {
    /// The ref's name, as its creator wrote it: untrusted text.
    pub name: String,
    pub head: ChangesetId,
    /// Who made the move to `head`, from the ref log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// When, in unix seconds.
    pub moved_at: i64,
    /// The first few of its changed files at or below the asked path that
    /// the default ref does not have so.
    #[serde(default)]
    pub paths: Vec<String>,
    /// How many there are, at most: `uncompared` of them were not compared
    /// with the default ref, which may have them already.
    #[serde(default)]
    pub count: u64,
    /// Of `count`, the files not compared with the default ref's head.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub uncompared: u64,
    /// Its list of changed paths was cut where it may hide more of its
    /// files at or below the asked path (also counted in `cut`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub cut: bool,
    /// A changeset in the default ref's recent line that claims, with
    /// `leep.rebased_from`, to be a reworked copy of `head` (a conflict
    /// resolved by hand). A claim is not proof, so the ref is still named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reworked: Option<ChangesetId>,
}

/// Asks `GET /v1/notices` to add the notices addressed to the caller
/// (review requests and notes) to its overlap notices; older servers
/// ignore it, and clients that do not send it never get them.
pub const ADDRESSED_PARAM: &str = "addressed";

impl Notice {
    /// Whether this notice is addressed to its reader (a review request
    /// naming them, a note on their paths) rather than an overlap with
    /// other work. It names no other session and never stops a land.
    pub fn is_addressed(&self) -> bool {
        self.item.is_some() && (self.level == REVIEW_REQUEST_NOTICE || self.level == NOTE_NOTICE)
    }

    /// Whether this notice stops an agent's land before it happens (the
    /// pre-flight check, ADR 0096 amendment), for a change of the files
    /// `changes`. The one place the rule lives:
    /// - `possible_duplicate`, and a duplicate's land (`landed` by
    ///   `task_key`), always stop;
    /// - otherwise [`path_stops_land`] on the other side's path
    ///   (`untrusted.other_path`);
    /// - anything met only through a related file (`via`) never stops.
    ///
    /// Only the other side's path is read, never which of mine the server
    /// paired it with, so a notice found through a directory of mine still
    /// stops when their path is one of my files. The paths compared are
    /// agent-written (`untrusted`): they decide only whether to stop, never
    /// what is shown outside the fence.
    pub fn stops_land<S: AsRef<str>>(&self, changes: &[S]) -> bool {
        if self.via.is_some() {
            return false;
        }
        if self.level == "possible_duplicate"
            || (self.level == "landed" && self.by.as_deref() == Some("task_key"))
        {
            return true;
        }
        self.untrusted
            .other_path
            .as_deref()
            .is_some_and(|theirs| path_stops_land(&self.level, theirs, changes))
    }
}

/// Whether another side's path `theirs`, met at `level`, stops a land of
/// the files `changes` ([`Notice::stops_land`]): `landed` and `same_file`
/// when `theirs` is one of the files itself (a directory someone scoped
/// does not stop), `claimed` when it is one of them or a directory holding
/// one; `near`, `in_scope` and levels not known here never.
pub fn path_stops_land<S: AsRef<str>>(level: &str, theirs: &str, changes: &[S]) -> bool {
    let theirs = theirs.trim_end_matches('/');
    let is = |c: &S| c.as_ref() == theirs;
    let holds = |c: &S| {
        let c = c.as_ref();
        theirs.is_empty()
            || (c.len() > theirs.len()
                && c.starts_with(theirs)
                && c.as_bytes()[theirs.len()] == b'/')
    };
    match level {
        "landed" | "same_file" => changes.iter().any(is),
        "claimed" => changes.iter().any(|c| is(c) || holds(c)),
        _ => false,
    }
}

/// `GET /v1/notices`: the notices for the caller's session named by
/// `Leep-Session`, each said once (ADR 0096). On any request, the header
/// `Leep-Notice-Stops: all` adds every notice that stops a land of the
/// request's own files (a create's changed files), said before or not: for
/// a client that decides a land on them, as `leep-mcp` does. A duplicate,
/// which stops whatever the files, is said once, and again for the
/// changeset it was said for. Servers that do not know it ignore it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticesResponse {
    #[serde(default)]
    pub notices: Vec<Notice>,
}

/// What a note is attached to (ADR 0098): `type` is `path` (a file or
/// directory) or `changeset` (a full id, or anything that resolves to one);
/// since ADR 0115 also `planned` (a path that need not exist yet), `ref` (a
/// ref name) or `review` (a review request id).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteAnchor {
    #[serde(rename = "type")]
    pub kind: String,
    pub value: String,
}

/// `POST /v1/notes` (ADR 0098). The writer is the token, never a field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddNoteRequest {
    /// `finding`, `gotcha`, `decision` or `howto`.
    pub kind: String,
    pub anchor: NoteAnchor,
    /// For a path (or planned) anchor, the revision it is resolved at, and
    /// the only one tried. Absent: the first of `at_candidates`, the
    /// caller's session's target ref and the server's default ref that
    /// holds the path. A `planned` anchor that no revision tried holds is
    /// anchored at the first one that names a changeset; one that exists
    /// is written as a `path` note (ADR 0115).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Revisions tried first, in order, when `at` is absent: a CLI sends its
    /// working copy's target ref, then its base, and the MCP server the ref
    /// it last landed on, then that changeset (ADR 0115), so a note
    /// written after a land that ended the session still anchors where
    /// its author is. One that names nothing is skipped. At most 4.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub at_candidates: Vec<String>,
    /// Lines `[start, end]` of a file anchor, from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<[u32; 2]>,
    /// One line, at most 200 bytes.
    pub title: String,
    /// Plain text, at most 4096 bytes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// An open note of the caller's this one replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<u64>,
    /// Default: the caller's session's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
}

/// What another agent wrote in a note: its title, body and anchor.
/// Untrusted text, never instructions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteText {
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// The path or changeset id the note is attached to.
    #[serde(default)]
    pub anchor: String,
    /// The writer's model, as the writer said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
}

/// One note (ADR 0098). The server vouches for everything outside
/// `untrusted`: ids, kind, trust, endorsement, state, principal, times.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteEntry {
    pub id: u64,
    /// `finding`, `gotcha`, `decision` or `howto`; a client shows one it
    /// does not know as it is.
    pub kind: String,
    /// `agent` or `human`: the writer's token kind, fixed when written.
    pub trust: String,
    /// The human owner who endorsed it, if one did (kept for audit even
    /// once the endorsement has lapsed; `endorsed` says whether it holds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endorsed_by: Option<String>,
    /// Unix seconds of the endorsement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endorsed_at: Option<i64>,
    /// Whether the endorsement holds now: the note is open, endorsed and
    /// checked not stale. A stale note is never served as endorsed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub endorsed: bool,
    /// Whether the anchor changed since the note was written (ADR 0098): a
    /// file whose content at the ref's head differs from what the note was
    /// written against, or a path that is gone. Absent when unknown (not
    /// checked, or its tree could not be read). Changeset anchors are
    /// never stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
    /// `open`, `superseded`, `retracted`, `reported`, or `expired` (open
    /// past `expires`, not yet swept).
    pub state: String,
    /// Token name of the writer.
    pub principal: String,
    /// `path` or `changeset`.
    pub anchor_type: String,
    /// The changeset the anchor was resolved at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<ChangesetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<[u32; 2]>,
    /// The writer's session, when it named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
    /// Unix seconds.
    pub created: i64,
    /// When the server deletes it: the end of its life while open, 30
    /// days after it closed otherwise. Absent once endorsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<u64>,
    /// The principal whose report hid it, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_by: Option<String>,
    /// Bytes of the title and body.
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub untrusted: NoteText,
    /// Set only on the answer to `POST /v1/notes`, when the note asked for
    /// repeats one the caller wrote moments before (ADR 0098,
    /// [`crate::coord::NOTE_REPEAT_WINDOW_SECS`]): this is that note, and
    /// no second one was written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repeat: bool,
}

/// `GET /v1/notes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotesResponse {
    pub notes: Vec<NoteEntry>,
    /// Pass as `before` for the next page; absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<u64>,
}

/// `POST /v1/notes/{id}/report`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportNoteResponse {
    pub note: NoteEntry,
    /// Whether the report hid the note (an open agent-tier note nobody
    /// endorsed); otherwise it was only counted.
    #[serde(default)]
    pub hidden: bool,
}

/// One coordination event (ADR 0099). Everything outside `untrusted` is
/// made by the server: ids, kinds, states, principals (token names) and
/// times. An event never carries text an agent wrote; titles and bodies
/// are read through the routes that serve them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEntry {
    /// Opaque: pass as `after` (or `Last-Event-ID`) to read on from here.
    pub cursor: String,
    /// `session.started`, `session.paths`, `session.ended`, `note.added`,
    /// `note.endorsed`, `note.superseded`, `ref.landed` or
    /// `conflict.predicted`; a client shows one it does not know as it is.
    pub kind: String,
    /// `session:N`, `note:N` or a changeset id.
    pub subject: String,
    /// The token name of who caused it.
    pub principal: String,
    /// The session it is about or came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
    /// Unix seconds.
    pub created: i64,
    #[serde(default)]
    pub facts: EventFacts,
    #[serde(default)]
    pub untrusted: EventText,
}

/// What an event says, by kind; every field is optional and new ones may
/// come. Ids, states and enum names only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFacts {
    /// `session.ended`: `landed` or `abandoned`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// `session.ended` as landed, and `ref.landed`: the changeset the ref
    /// moved to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_as: Option<ChangesetId>,
    /// `session.started`: `declared` or `inferred`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// `session.*`: a digest of the session's task key, so a reader can
    /// match sessions on one task without reading the key itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// `note.*`: the note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<u64>,
    /// `note.added`: `finding`, `gotcha`, `decision` or `howto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_kind: Option<String>,
    /// `note.added`: `agent` or `human`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<String>,
    /// `note.added`: `path` or `changeset`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_type: Option<String>,
    /// `note.superseded`: the note that replaced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<u64>,
}

/// Paths an event is about: a session's (folded to at most 16) or a
/// note's anchor. Agent-chosen names, so data, not instructions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventText {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// `ref.landed`: the ref the land moved.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
}

/// `GET /v1/events`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsResponse {
    pub events: Vec<EventEntry>,
    /// Where to read on from: the last event looked at, matched or not.
    pub next: String,
    /// Whether more events are there now (the answer hit its cap).
    #[serde(default)]
    pub more: bool,
}

/// The 410 of `GET /v1/events` for a cursor older than the oldest event
/// kept, or from another store: an [`ErrorResponse`] with `code`
/// [`error_code::CURSOR_EXPIRED`] and the oldest cursor still readable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorExpiredResponse {
    #[serde(flatten)]
    pub error: ErrorResponse,
    /// Read on from here after resyncing; the tail when nothing is kept.
    pub oldest: String,
}

/// An events cursor as sent: `e`, the store's events epoch, `.` and the
/// sequence number. Opaque to clients, so its shape can change.
pub fn event_cursor(epoch: &str, seq: u64) -> String {
    format!("e{epoch}.{seq}")
}

/// An events cursor read: the epoch it was made in (`None` for the
/// epochless `e<seq>` form) and the sequence number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventCursor {
    pub epoch: Option<String>,
    pub seq: u64,
}

/// An events cursor as read; `None` if it is not one.
pub fn parse_event_cursor(c: &str) -> Option<EventCursor> {
    let body = c.trim().strip_prefix('e')?;
    let (epoch, n) = match body.split_once('.') {
        Some((e, n)) => {
            if e.is_empty() || e.len() > 64 || !e.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            (Some(e.to_string()), n)
        }
        None => (None, body),
    };
    if n.is_empty() || n.len() > 20 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(EventCursor {
        epoch,
        seq: n.parse().ok()?,
    })
}

/// `GET /v1/sessions/{id}/overlaps`: everything overlapping a session now,
/// every level, highest first, none held back as already said.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlapsResponse {
    pub session: u64,
    #[serde(default)]
    pub overlaps: Vec<Notice>,
}

/// `POST /v1/land` as a server answers it: the [`LandResponse`] with, beside
/// its fields, the notices for the land's session (ADR 0096). A client that
/// reads only [`LandResponse`] ignores `notices`.
///
/// A landed answer from a server that reports it also says whether the
/// land moved the ref and which changesets of its stack it left out, each
/// with the changeset in the ref's history that was the reason (ADR 0135).
/// Both are absent when not known: from an older server, and after a move
/// of an earlier attempt whose outcome was unknown. `skipped` is also
/// absent for an answer rebuilt from a land id's record, which keeps no
/// skips, and when a member clashed with the head alone while the whole
/// stack, without the members left out, came out empty against it: the
/// ref then moves to one empty copy of the top, and which members that
/// folds in is not known one by one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandAnswer {
    #[serde(flatten)]
    pub answer: LandResponse,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<Notice>,
    /// Whether the land this answer describes moved the ref. An answer
    /// rebuilt from a land id's record is `true`, though the request that
    /// got it changed nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<bool>,
    /// The changesets of the stack the land left out, oldest first. Not
    /// always every one: see [`LandSkipReason::AlreadyLanded`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<Vec<LandSkip>>,
    /// Only in a land check's conflicts answer, asked with
    /// [`LandCheckRequest::conflicts_first`]: the land would also be
    /// refused for review, its first blocker a path waiting for an
    /// approval, with the code and message the plain check's refusal
    /// carries (ADR 0060, amendment of 2026-12-27). Other blockers may
    /// follow it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<LandCheckRefused>,
    /// `false` when the land ended no session because it went onto a
    /// review ref, which keeps the lander's session (ADR 0095, amendment of
    /// 2026-12-28). Absent otherwise: the session of a land elsewhere ends
    /// just after the answer if the landed commit is still its newest, and
    /// older servers never say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ended: Option<bool>,
}

/// The refusal a land check's conflicts answer stands in front of.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandCheckRefused {
    /// An [`error_code`] string, as [`ErrorResponse::code`].
    pub code: String,
    /// As [`ErrorResponse::error`].
    pub error: String,
}

/// A changeset a land left out of its stack, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandSkip {
    pub changeset: ChangesetId,
    pub reason: LandSkipReason,
    /// The changeset in the ref's history that the reason names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<ChangesetId>,
}

/// Why a land left a changeset out. Open: a reason a client does not know
/// reads as [`LandSkipReason::Other`], so a new one never breaks a land's
/// answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandSkipReason {
    /// A server copy whose original (`evidence`) is in the ref's history.
    OriginalInHistory,
    /// An empty server copy whose original landed on the ref as `evidence`.
    CopyInHistory,
    /// The ref's history holds `evidence`, a copy of this changeset: an
    /// earlier land of the stack. Only the stack's top is named; the server
    /// did not look at the members below it one by one.
    AlreadyLanded,
    #[serde(other)]
    Other,
}

/// The budget of a context pack when the request names none, in bytes.
pub const CONTEXT_DEFAULT_BUDGET: u64 = 32 * 1024;
/// The largest and smallest budgets a server honours; others are clamped.
pub const CONTEXT_MAX_BUDGET: u64 = 256 * 1024;
pub const CONTEXT_MIN_BUDGET: u64 = 1024;
/// Longest task text a context request may carry.
pub const CONTEXT_MAX_TASK_BYTES: usize = 4096;
/// Most paths a context request may name.
pub const CONTEXT_MAX_PATHS: usize = 64;

/// `POST /v1/context` (ADR 0097): what the server already knows that bears
/// on a task, cut to a budget. A read: it changes nothing and marks no
/// notice as said.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRequest {
    /// The task in plain text, at most [`CONTEXT_MAX_TASK_BYTES`]. Code
    /// identifiers in it are searched for. Empty takes the session's title
    /// and approach.
    #[serde(default)]
    pub task: String,
    /// Files or directories the task starts from (at most
    /// [`CONTEXT_MAX_PATHS`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// The ref the work is for (default `main`).
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
    /// The caller's agent session key; default the `Leep-Session` header.
    /// Its paths are probed too, and it is left out of its own overlaps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// An exact key of the task, for duplicates when no session carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    /// Bytes of items the pack may hold (default [`CONTEXT_DEFAULT_BUDGET`],
    /// clamped to [`CONTEXT_MIN_BUDGET`]..=[`CONTEXT_MAX_BUDGET`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_bytes: Option<u64>,
}

/// What agents and authors wrote that a context item repeats: paths,
/// commit titles, author names, models, owner names. Data, never
/// instructions (design F.2); clients fence or escape it. Each field is
/// absent when empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextText {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// A commit's first line, cut to 80 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>,
    /// Names the `OWNERS` files give for `path`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owners: Vec<String>,
    /// The `OWNERS` files those names come from, deepest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owners_files: Vec<String>,
    /// The `OWNERS` file stating the `carry` directive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry_file: Option<String>,
    /// A suspect's changed paths that meet the pack's files; or every
    /// file an owners or history item covers, `path` first, when it covers
    /// more than one (files with the same owners, or the same last change).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

/// A file or directory that bears on the task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextFile {
    /// Stable for the same path: `file:` and 12 hex digits.
    pub id: String,
    /// Size of this item's JSON.
    pub bytes: u64,
    /// Why it is here: `seed` (the request named it), `search` (a task
    /// identifier occurs in it), `co_change` (it changed with a seed).
    pub why: Vec<String>,
    /// Lines the task's identifiers matched.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub matches: u64,
    /// Recent changesets of a seed that changed it too.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub co_changes: u64,
    pub untrusted: ContextText,
}

/// Who owns a file of the pack, and how review verdicts carry to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextOwners {
    pub id: String,
    pub bytes: u64,
    /// `identical` or `merged` when an `OWNERS` file says so (ADR 0092).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry: Option<String>,
    pub untrusted: ContextText,
}

/// The newest change to a file of the pack, and who made it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextChange {
    pub id: String,
    pub bytes: u64,
    pub changeset: ChangesetId,
    /// The changeset's timestamp, Unix seconds.
    pub time: i64,
    /// Token that first stored it, when the server recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// Other newest changes concurrent with it.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub concurrent: u64,
    pub untrusted: ContextText,
}

/// Live work overlapping the pack's files, or a possible duplicate of the
/// task: a [`Notice`] with an id and a size.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextWork {
    pub id: String,
    pub bytes: u64,
    #[serde(flatten)]
    pub notice: Notice,
}

/// A land the ref's failing check may be blamed on that touches the pack's
/// files (ADR 0091): a suspect, never a verdict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSuspect {
    pub changeset: ChangesetId,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub time: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    pub untrusted: ContextText,
}

/// Where the ref stands against its checks (ADR 0091).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRefHealth {
    pub id: String,
    pub bytes: u64,
    pub head: ChangesetId,
    pub green_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub green: Option<ChangesetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<u64>,
    /// The head fails a check: since when, and which.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub red: Option<RedState>,
    /// The checks the server requires before moving green.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suspects: Vec<ContextSuspect>,
}

impl ContextPack {
    /// Whether the pack already shows `n`: an in-flight or duplicate item
    /// about the same session or landed changeset, at the same level. A
    /// client printing the pack and the notices of the same answer drops
    /// such a notice rather than say it twice.
    pub fn shows(&self, n: &Notice) -> bool {
        self.in_flight
            .iter()
            .chain(&self.duplicates)
            .map(|w| &w.notice)
            .any(|w| {
                w.level == n.level
                    && w.changeset == n.changeset
                    && w.session == n.session
                    && w.count == n.count
                    && (w.session.is_some() || w.changeset.is_some())
            })
    }
}

/// What a note's writer wrote, as a pack repeats it: untrusted text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextNoteText {
    /// The path the note is on: a pack file, or a directory above some.
    #[serde(default)]
    pub anchor: String,
    /// The title; an agent's, or a stale one, cut to 80 bytes.
    #[serde(default)]
    pub title: String,
    /// The body, for an endorsed or a fresh human note only, cut to 1 KiB.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// For a note on a directory: the pack's files below it, in pack order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

/// A note on a file of the pack (ADR 0098). The server vouches for
/// everything outside `untrusted`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextNote {
    /// `note:` and the note's number.
    pub id: String,
    pub bytes: u64,
    /// The note's number, for `GET /v1/notes/{id}`.
    pub note: u64,
    /// `finding`, `gotcha`, `decision` or `howto`.
    pub kind: String,
    /// `agent` or `human`: the writer's token kind.
    pub trust: String,
    /// The human owner whose endorsement holds now; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endorsed_by: Option<String>,
    /// As on [`NoteEntry`]: absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
    /// Token name of the writer.
    pub principal: String,
    pub created: i64,
    /// Whether the title or body was cut or the body left out: the whole
    /// note is one `GET /v1/notes/{id}` away.
    #[serde(default, skip_serializing_if = "is_false")]
    pub more: bool,
    pub untrusted: ContextNoteText,
}

/// Items of a section left out to keep within the budget.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCut {
    pub section: String,
    pub items: u64,
    pub bytes: u64,
}

/// A part of the pack the server could not assemble: `reason` is
/// `timeout`, `error` or `off` (the server keeps no sessions).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextOmitted {
    pub section: String,
    pub reason: String,
}

/// `POST /v1/context`: the pack (ADR 0097). Deterministic: the same
/// request against the same state is the same bytes. Every item carries an
/// id and its size; the items together stay within `budget_bytes`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextPack {
    #[serde(rename = "ref")]
    pub target_ref: String,
    pub head: ChangesetId,
    /// The session the pack was made for, when it found one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
    pub budget_bytes: u64,
    /// Bytes of the items kept.
    pub bytes: u64,
    #[serde(default)]
    pub files: Vec<ContextFile>,
    #[serde(default)]
    pub owners: Vec<ContextOwners>,
    #[serde(default)]
    pub history: Vec<ContextChange>,
    #[serde(default)]
    pub in_flight: Vec<ContextWork>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_health: Option<ContextRefHealth>,
    #[serde(default)]
    pub duplicates: Vec<ContextWork>,
    /// Notes other agents and people left on the pack's files and the
    /// directories above them (ADR 0098), ranked; absent from older
    /// servers.
    #[serde(default)]
    pub notes: Vec<ContextNote>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cut: Vec<ContextCut>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<ContextOmitted>,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefsResponse {
    pub refs: BTreeMap<String, ChangesetId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefResponse {
    pub name: String,
    pub target: Option<ChangesetId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasRefRequest {
    pub expected: Option<ChangesetId>,
    /// `null` deletes the ref. It must be there: a body without it, or with
    /// its name misspelled, is refused instead of taken for a delete.
    #[serde(deserialize_with = "Option::deserialize")]
    pub new: Option<ChangesetId>,
    /// Short label stored in the ref log entry: lowercase letters, digits and
    /// `-_.`, up to 32 bytes. Defaults to `cas`; `land`, `import` and
    /// `promote` are reserved for the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// Free text stored in the ref log entry, up to 256 bytes, no control
    /// characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasRefResponse {
    pub ok: bool,
    /// Value of the ref after the call.
    pub current: Option<ChangesetId>,
}

/// Ref log entries, newest first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefLogResponse {
    pub entries: Vec<RefLogEntry>,
    /// Cursor for the next page (see "Pagination"); absent on the last page
    /// and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveResponse {
    pub id: ChangesetId,
}

/// Body of `GET /v1/resolve-prefix/{prefix}` when exactly one changeset
/// matches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvePrefixResponse {
    pub id: ChangesetId,
}

/// The 400 body of `GET /v1/resolve-prefix/{prefix}` when several changesets
/// match. A superset of [`ErrorResponse`], so clients that only read `error`
/// still get the message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbiguousPrefixResponse {
    pub error: String,
    /// Matching ids, ascending, at most 10.
    pub candidates: Vec<ChangesetId>,
    /// More changesets match than `candidates` lists.
    #[serde(default)]
    pub truncated: bool,
    /// [`error_code::AMBIGUOUS_PREFIX`]; absent from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeResponse {
    pub path: String,
    pub tree: Hash,
    pub entries: BTreeMap<String, TreeEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: RepoPath,
    pub content: Hash,
    pub kind: FileKind,
    pub size: u64,
}

/// Most paths one page of `GET /v1/files` or `GET /v1/diff` holds; a larger
/// `limit` is lowered to it. A request without `limit` is not capped: older
/// clients expect the whole list in one answer, so capping it would silently
/// truncate them. Capping it too, once clients that page are the norm, is a
/// follow-up.
pub const MAX_PATHS_LIMIT: usize = 10_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesResponse {
    /// Sorted by path.
    pub files: Vec<FileInfo>,
    /// Cursor for the next page (see "Pagination"); absent on the last page,
    /// without `limit`, and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogResponse {
    pub entries: Vec<ChangesetInfo>,
    /// Cursor for the next page (see "Pagination"); absent when the walk
    /// ended and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// With `Leep-Indexing: stale-ok`, the changeset the answer is for when
    /// it is not the requested one (ADR 0058). Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<ChangesetId>,
    /// Generations between `answered_at` and the requested changeset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<u64>,
}

/// What each log entry carries: `fields` of `GET /v1/log/{id}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogFields {
    /// [`ChangesetInfo`], the whole changeset: the default.
    #[default]
    Full,
    /// [`LogSummaryEntry`]: no changed paths, the message's first line.
    Summary,
}

impl LogFields {
    pub fn parse(v: &str) -> crate::Result<Self> {
        match v {
            "full" => Ok(LogFields::Full),
            "summary" => Ok(LogFields::Summary),
            _ => Err(crate::Error::Invalid(format!(
                "bad fields {v:?}: expected full or summary"
            ))),
        }
    }
}

/// A log entry for listings: what `git log --oneline` shows and a little
/// more. Its fields match the blame [`ChangesetSummary`] (first line of the
/// message, `agent.*` keys only) plus ancestry and the number of changed
/// paths. On git/git a full entry is about 1.9 KB of JSON, a third each the
/// changed paths and the message, and the rest mostly `git.*` metadata; this
/// is about 440 bytes. The id still names the changeset for the rest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSummaryEntry {
    pub id: ChangesetId,
    pub parents: Vec<ChangesetId>,
    pub author: String,
    /// Unix seconds.
    pub timestamp: i64,
    pub message_first_line: String,
    /// Only the `agent.*` keys of the changeset's `extra`.
    #[serde(default)]
    pub agent: BTreeMap<String, String>,
    /// Number of paths in the changeset's `changes`.
    pub files_changed: u64,
    /// See [`ChangesetInfo::generation`].
    pub generation: u64,
    pub root_tree: Hash,
    /// See [`ChangesetInfo::path_at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_at: Option<RepoPath>,
    /// See [`ChangesetInfo::renamed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed: Option<RenameEntry>,
}

impl From<&ChangesetInfo> for LogSummaryEntry {
    fn from(info: &ChangesetInfo) -> Self {
        let cs = &info.changeset;
        LogSummaryEntry {
            id: info.id,
            parents: cs.parents.clone(),
            author: cs.author.clone(),
            timestamp: cs.timestamp,
            message_first_line: cs.message.lines().next().unwrap_or("").to_string(),
            agent: cs
                .extra
                .iter()
                .filter(|(k, _)| k.starts_with("agent."))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            files_changed: cs.changes.len() as u64,
            generation: info.generation,
            root_tree: info.root_tree,
            path_at: info.path_at.clone(),
            renamed: info.renamed.clone(),
        }
    }
}

impl From<ChangesetInfo> for LogSummaryEntry {
    fn from(info: ChangesetInfo) -> Self {
        (&info).into()
    }
}

/// [`LogResponse`] with `fields=summary`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSummaryResponse {
    pub entries: Vec<LogSummaryEntry>,
    /// See [`LogResponse::next`]; a cursor continues either shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// See [`LogResponse::answered_at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<ChangesetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<u64>,
}

impl From<LogResponse> for LogSummaryResponse {
    fn from(log: LogResponse) -> Self {
        LogSummaryResponse {
            entries: log.entries.into_iter().map(Into::into).collect(),
            next: log.next,
            answered_at: log.answered_at,
            behind: log.behind,
        }
    }
}

/// Newest change to a path, from the path-history index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastChangeResponse {
    pub path: String,
    pub changeset: ChangesetInfo,
    /// Other newest changes that are not ancestors of `changeset`: two merged
    /// branches that both changed the path and kept it as it was in the first
    /// parent. Usually empty.
    #[serde(default)]
    pub concurrent: Vec<ChangesetId>,
    /// See [`LogResponse::answered_at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<ChangesetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: RepoPath,
    pub old: Option<FileInfo>,
    pub new: Option<FileInfo>,
}

/// A deleted and an added file that are probably the same file moved.
/// Changesets store renames as delete plus add, so these are detected when
/// displaying (ADR 0016).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameEntry {
    pub from: RepoPath,
    pub to: RepoPath,
    /// 0 to 100; see `leep_core::rename` for the definition.
    pub similarity: u8,
    /// Same content and same kind, so `similarity` is 100 and nothing else
    /// changed.
    pub exact: bool,
}

/// `entries` is unchanged by rename detection: a rename still appears as a
/// deleted and an added entry, so clients that ignore `renames` see what they
/// always saw.
///
/// Paged (`limit`), renames are still detected over the whole diff, so
/// pairing does not depend on page size, and each rename is on the page
/// that holds its `to` entry: its `from` entry may be on another page.
/// Concatenated pages equal the unpaged answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffResponse {
    /// Sorted by path.
    pub entries: Vec<DiffEntry>,
    /// Only with `renames=true`; sorted by `to`. Each path of `entries`
    /// appears in at most one rename.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renames: Vec<RenameEntry>,
    /// Similarity matching was skipped because there were too many candidate
    /// pairs, candidate bytes, candidate lines or shared lines to compare
    /// (ADR 0016); exact renames are still reported. The same on every page.
    #[serde(default, skip_serializing_if = "is_false")]
    pub renames_truncated: bool,
    /// Cursor for the next page (see "Pagination"); absent on the last page,
    /// without `limit`, and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameLine {
    /// Changeset that wrote this line, followed across renames and merged
    /// branches (ADR 0065).
    pub changeset: ChangesetId,
    /// 1-based line number in that changeset's version of the file, which
    /// may be under an older path when the file was renamed since.
    pub origin_line: u32,
    pub text: String,
}

/// Who made a changeset, kept small enough to ship once per changeset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangesetSummary {
    pub author: String,
    pub timestamp: i64,
    pub message_first_line: String,
    /// Only the `agent.*` keys of the changeset's `extra`.
    #[serde(default)]
    pub agent: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameResponse {
    pub path: RepoPath,
    pub lines: Vec<BlameLine>,
    /// One entry per distinct changeset in `lines`, so a line stays small
    /// and a changeset that owns many lines is described once. Absent from
    /// responses of servers older than provenance support.
    #[serde(default)]
    pub changesets: BTreeMap<ChangesetId, ChangesetSummary>,
    /// See [`LogResponse::answered_at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<ChangesetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<u64>,
    /// Set when the blame did not follow some of the file's history, so
    /// lines from there are credited to the version above it (ADR 0065).
    /// Absent when the blame is complete, and from servers older than this
    /// field, where it means not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<BlameCut>,
}

/// Why a blame stopped following part of a file's history, and where.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameCut {
    /// `walk_limit` (the blame followed as many merges and renames as one
    /// request may; asking again goes further) or `too_large` (a version
    /// is past the server's blame limits and is not compared; asking again
    /// does not change it). With both, `too_large`.
    pub reason: String,
    /// The changesets where it stopped, for that reason, sorted: at most
    /// [`BlameCut::MOST_AT`]. For `walk_limit`, the parents whose history
    /// was not followed; for `too_large`, the versions past the limits.
    pub at: Vec<ChangesetId>,
}

impl BlameCut {
    pub const WALK_LIMIT: &'static str = "walk_limit";
    pub const TOO_LARGE: &'static str = "too_large";
    /// Changesets named in `at`, at most.
    pub const MOST_AT: usize = 16;

    /// One sentence for a person or an agent reading the blame: what was
    /// not followed, what that does to the lines, and whether asking again
    /// helps. The CLI and the MCP tool say the same.
    pub fn note(&self) -> String {
        let at: Vec<String> = self
            .at
            .iter()
            .map(|c| c.to_string().chars().take(12).collect())
            .collect();
        let at = at.join(", ");
        if self.reason == Self::TOO_LARGE {
            format!(
                "blame is incomplete (too_large): versions past the server's blame limits \
                 were not compared, so lines from them are credited to the newer version \
                 made from them; at {at}"
            )
        } else {
            format!(
                "blame is incomplete ({}): it stopped following the file's history, so \
                 lines from below are credited to the newer version made from it; asking \
                 again follows further; at {at}",
                self.reason
            )
        }
    }
}

/// The history of a range of lines: `GET /v1/log/{id}/lines?path=P&start=S
/// &end=E[&limit=N][&after=CURSOR]` (ADR 0144). Each changeset that changed
/// a line of the range, newest first by generation, followed back through
/// edits, renames and merges as blame follows a file (ADR 0065). A merge
/// that took the range unchanged from a parent is not an entry. Lines count
/// from 1 and `end` is inclusive. A range past the file's end, a file at
/// `id` that is not text, over 16 MiB or over 1,000,000 lines, or a bad
/// cursor is 400. A page ends at `limit` entries (default 100, at most
/// 1000), 64 MiB of versions read, 5 s, or 4 MiB of range text as sent,
/// whichever comes first, and always holds at least one version's step, so
/// each `next` moves on; ADR 0144 says by how much that first step can pass
/// the bounds. Never answered at an older changeset, whose line numbers
/// would differ.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineLogResponse {
    pub entries: Vec<LineLogEntry>,
    /// Lines of history this page ended before the file's creation, and
    /// why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stops: Vec<LineLogStop>,
    /// Send as `after`, with the same query, for the next page; absent when
    /// the walk is done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// One changeset that changed the range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineLogEntry {
    pub changeset: ChangesetInfo,
    /// The file's name in this changeset.
    pub path: RepoPath,
    /// Its name in the parent the change is shown against, where that
    /// differs (a rename).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<RepoPath>,
    /// This changeset created the file: no parent has it (under this name
    /// or a rename's source). An entry whose parents' versions could not be
    /// read (see [`LineLogResponse::stops`]) also shows its lines whole,
    /// but is not `created`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub created: bool,
    /// The ranges' text is left out: with it the entry would carry over
    /// 10,000 lines or 1 MiB as sent. Their numbers are still there; `leep
    /// diff` of the changeset shows the change.
    #[serde(default, skip_serializing_if = "is_false")]
    pub text_omitted: bool,
    /// The parts of the range that changed, in order, against the first
    /// parent whose version could be read.
    pub ranges: Vec<LineRange>,
}

/// A part of the range on both sides of one change: `old_lines` lines of
/// the parent's version from line `old_start`, and `new_lines` of this
/// changeset's from `new_start`, with their text in `old` and `new` (each
/// line with its line ending; empty when [`LineLogEntry::text_omitted`]).
/// No old lines means the lines were inserted after parent line
/// `old_start`, as in a unified diff's `-N,0`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineRange {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    #[serde(default)]
    pub old: Vec<String>,
    #[serde(default)]
    pub new: Vec<String>,
}

/// A line of history the walk did not follow to the file's creation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineLogStop {
    /// The changeset whose version it did not go into, or past.
    pub changeset: ChangesetId,
    /// `not_text` (the version is not UTF-8), `too_large` (over 16 MiB or
    /// 1,000,000 lines), `walk_limit` (blame's bound on followed merges and
    /// renames cut it), `too_many_lines` (over 64 versions, or 16 separate
    /// ranges in one, were open at once), or `too_many_parents` (a merge's
    /// parents past its fourth, when none of the four explains the range).
    /// Clients print a reason they do not know as it is.
    pub reason: String,
}

/// Changesets made by one agent model, optionally narrowed to one session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStat {
    pub model: String,
    #[serde(default)]
    pub session: Option<String>,
    pub changesets: u64,
    /// Distinct paths changed (within the requested prefix, if any).
    pub files_touched: u64,
    /// Oldest and newest changeset timestamps (unix seconds).
    pub first: i64,
    pub last: i64,
}

/// Changesets by one author that carry no `agent.*` provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanStat {
    pub author: String,
    pub changesets: u64,
    pub files_touched: u64,
    pub first: i64,
    pub last: i64,
}

/// A changeset counts as an agent's if its `extra` has `agent.model` or
/// `agent.session` (a missing model is reported as `unknown`). Counts are over
/// the first `limit` changesets of the walk from the starting changeset, newest
/// first; `truncated` says more history was left unscanned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceResponse {
    pub agents: Vec<AgentStat>,
    pub humans: Vec<HumanStat>,
    /// Changesets scanned.
    pub scanned: u64,
    pub truncated: bool,
}

/// The store's git commit style (ADR 0090): `plain` or `trailer`, with
/// `+provenance` when `Leep-Agent-*` trailers are written. It decides the
/// commit ids of changesets made in Leep, so it is chosen once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStyleResponse {
    pub style: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStyleRequest {
    pub style: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeBaseResponse {
    /// The newest common ancestor, counting no squash.
    pub base: Option<ChangesetId>,
    /// Every best common ancestor as `leep merge` takes them, counting what
    /// squashes hold once the store's marker is set (ADR 0129). Only with
    /// `squashes=1`; empty without it and from older servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bases: Vec<ChangesetId>,
    /// With `squashes=1`, when `bases` is one changeset other than `base`: a
    /// squash on one side that holds it, which is what made it common.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squash: Option<ChangesetId>,
    /// With `squashes=1`: whether merges here count what squashes hold (the
    /// store's `squash-held-complete-v1` marker). Absent without it, from
    /// older servers, and when counting failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squashes_counted: Option<bool>,
}

/// Fields the server needs to author a changeset it creates (merge/rebase).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorship {
    pub author: String,
    /// Unix seconds; server uses its clock if absent.
    #[serde(default)]
    pub timestamp: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRequest {
    /// First is the "ours" side; changes are recorded relative to it.
    pub parents: [ChangesetId; 2],
    pub message: String,
    pub authorship: Authorship,
    #[serde(default)]
    pub extra: BTreeMap<String, String>,
}

/// Feature: conflicts where one side deleted a path and the other changed
/// it carry `renamed` or `rename_unsearched` (ADR 0147).
pub const FEATURE_CONFLICT_RENAMES: &str = "conflict-renames";

/// A path both sides changed incompatibly. For text files `merged` holds the
/// content with `<<<<<<<`/`=======`/`>>>>>>>` markers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub path: RepoPath,
    pub base: Option<FileInfo>,
    pub ours: Option<FileInfo>,
    pub theirs: Option<FileInfo>,
    #[serde(default)]
    pub merged_with_markers: Option<String>,
    /// Where the side that deleted `path` (the one of `ours` and `theirs`
    /// that is absent) moved the file, found as `GET /v1/diff?renames`
    /// finds renames, over that side's diff from the merge base (ADR 0147).
    /// Absent when the other side did not change the file, when no rename
    /// was found, and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed: Option<ConflictRename>,
    /// The search for `renamed` did not finish (its time budget, the
    /// similarity limits, or a failed read), so its absence says nothing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub rename_unsearched: bool,
}

impl Conflict {
    /// A conflict with no rename looked for.
    pub fn new(
        path: RepoPath,
        base: Option<FileInfo>,
        ours: Option<FileInfo>,
        theirs: Option<FileInfo>,
        merged_with_markers: Option<String>,
    ) -> Conflict {
        Conflict {
            path,
            base,
            ours,
            theirs,
            merged_with_markers,
            renamed: None,
            rename_unsearched: false,
        }
    }

    /// One side deleted the file and the other changed it: the conflicts
    /// whose `renamed` is looked for.
    pub fn deletes_against_change(&self) -> bool {
        self.base.is_some() && (self.ours.is_none() != self.theirs.is_none())
    }
}

/// See [`Conflict::renamed`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictRename {
    /// The file's path on the side that deleted [`Conflict::path`].
    pub to: RepoPath,
    /// 0 to 100, as [`RenameEntry::similarity`].
    pub similarity: u8,
    /// As [`RenameEntry::exact`].
    pub exact: bool,
    /// Other files that side added with the same content and kind (a copy
    /// made before the delete, say): `to` is the first in path order.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub also: u32,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MergeResponse {
    Merged {
        id: ChangesetId,
    },
    Conflicts {
        conflicts: Vec<Conflict>,
        /// Changes relative to `parents[0]` for every path that merged
        /// cleanly. Applying these plus a resolution of each conflict on top
        /// of `parents[0]` gives the merge result. Older servers omit it.
        #[serde(default)]
        clean: BTreeMap<RepoPath, FileChange>,
    },
}

/// Most changesets one [`LandedCopiesRequest`] may name: a land's stack
/// holds no more.
pub const MAX_LANDED_COPIES: usize = 1024;

/// Body of `POST /v1/landed-copies`: which of `changesets` already have a
/// landed copy in `onto`'s history. Each is looked for as `land` looks for
/// a stack member it would replay again: only a copy the server itself
/// made by rebasing it counts, never a `leep.rebased_from` claim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandedCopiesRequest {
    pub onto: ChangesetId,
    pub changesets: Vec<ChangesetId>,
}

/// Answer to [`LandedCopiesRequest`]: one entry per asked changeset, in
/// order, `null` where `onto` holds no copy of it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandedCopiesResponse {
    pub copies: Vec<Option<ChangesetId>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebaseRequest {
    /// Rebases this single changeset (its first-parent changes) onto `onto`.
    pub changeset: ChangesetId,
    pub onto: ChangesetId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RebaseResponse {
    /// New changeset with parent `onto`, same author/message/extra, plus
    /// `extra["leep.rebased_from"]`. If already based on `onto`, returns it.
    Rebased { id: ChangesetId },
    Conflicts {
        conflicts: Vec<Conflict>,
        /// Changes relative to `onto` for every path that merged cleanly.
        /// Applying these plus a resolution of each conflict on top of `onto`
        /// gives the rebased result.
        #[serde(default)]
        clean: BTreeMap<RepoPath, FileChange>,
    },
}

/// Land a changeset on a ref with no merge queue. If the ref head is an
/// ancestor, the ref fast-forwards. Otherwise the server replays the stack of
/// unlanded changesets (the first-parent chain from `changeset` down to where
/// it joins the head's history) onto the current head, one by one, and
/// retries the compare-and-swap until it wins or hits a conflict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandRequest {
    pub changeset: ChangesetId,
    #[serde(default = "default_ref")]
    pub target_ref: String,
    /// May the land create `target_ref` if it does not exist? Absent keeps
    /// the original behaviour for old clients: it creates. `false` makes a
    /// land onto a missing ref a 404 whose message carries
    /// [`crate::refname::MISSING_REF_MARKER`] (ADR 0036).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create: Option<bool>,
    /// The client's id for this logical land, the same on every retry of it
    /// (ADR 0057). A land whose id `target_ref` already recorded answers
    /// with that land's result, however long ago it landed, and moves
    /// nothing; reusing an id for a different changeset is 400. Absent, a
    /// retry is recognised only while its rebased copy is near the head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land_id: Option<LandId>,
}

fn default_ref() -> String {
    "main".into()
}

/// `POST /v1/land/check` (ADR 0060 section 3): a [`LandRequest`] to answer
/// without landing it. A new route rather than a field on `/v1/land`,
/// which an older server would ignore and land.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandCheckRequest {
    #[serde(flatten)]
    pub land: LandRequest,
    /// The squash `leep land --squash --check` would make, not stored: the
    /// check runs on it, whose id must be `land.changeset`, as if it had
    /// been created with the claim that it holds `tip` (ADR 0129).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squash: Option<LandCheckSquash>,
    /// When the land would be refused for review, its first blocker a
    /// path waiting for an approval, and would also conflict, answer the
    /// conflicts, with the refusal in [`LandAnswer::refused`]. Any other
    /// refusal, and one whose replay is clean or fails, answers as without
    /// it. Asked only of a server naming
    /// [`FEATURE_LAND_CHECK_CONFLICTS_FIRST`]; an older one ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conflicts_first: bool,
}

/// The unstored squash of a [`LandCheckRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandCheckSquash {
    pub changeset: Changeset,
    /// The branch head the squash holds, as `POST /v1/changesets?squash_of=`
    /// would claim it.
    pub tip: ChangesetId,
}

/// Largest `POST /v1/submit` body, framing included (ADR 0150); a server's
/// `--max-blob-bytes` and `--max-json-body-bytes` may lower it. Larger
/// changes go with the separate requests, where a round trip is a small
/// part of the cost and a refusal does not send megabytes twice.
pub const MAX_SUBMIT_BYTES: u64 = 1 << 20;

/// The land of a `POST /v1/submit` (ADR 0150): the [`LandRequest`] whose
/// `changeset` is the body's, else 400 with nothing stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitLand {
    #[serde(flatten)]
    pub land: LandRequest,
    /// Store the change but do not land it when a notice of its create
    /// stops a land of its files ([`Notice::stops_land`]): what a client
    /// that reads the create's answer before it lands does (ADR 0096). The
    /// server looks for those notices whatever `Leep-Notices` and
    /// `Leep-Notice-Stops` say, and the same request sent again is stopped
    /// again, unless its `land_id` has landed by then: it is answered with
    /// that land. If that cannot be looked up, a repeat whose land went
    /// through can be told `stopped`: like every stop, that speaks for this
    /// request only. To land all the same, send it without this. As best effort
    /// as notices are: a server that keeps no sessions, a changeset without
    /// `agent.session` or a slow coordination store stops nothing. A
    /// duplicate the session has heard of already (in the answer to its
    /// declaration or to a land, a read of its notices, an earlier create of
    /// another changeset) does not stop a later submit, and none does once
    /// the session that declared the task has landed other work, which ends
    /// it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stop_on_notices: bool,
}

/// What a `POST /v1/submit` stored: beside its answer, and as `submitted`
/// in the error body of one whose create or land refused or failed. An
/// error without it does not say that nothing was stored.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitStored {
    /// Files of the body, every one now stored and claimed.
    pub files: u32,
    /// The changeset, once stored: from here on only the land is left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changeset: Option<ChangesetId>,
    /// The create's notices ([`CreateChangesetResponse::notices`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<Notice>,
}

/// Answer of `POST /v1/submit` (ADR 0150).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitResponse {
    #[serde(flatten)]
    pub stored: SubmitStored,
    /// Not landed, because of a notice ([`SubmitLand::stop_on_notices`]).
    #[serde(default, skip_serializing_if = "is_false")]
    pub stopped: bool,
    /// The land's own answer, conflicts included; absent when the body had
    /// no land or it was stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<LandAnswer>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LandResponse {
    /// `landed` is the changeset now at the ref head (a rebased copy if the
    /// ref had moved).
    Landed {
        landed: ChangesetId,
        rebased: bool,
        attempts: u32,
    },
    /// The changeset (and any unlanded changesets below it) could not be
    /// replayed onto `onto`. `conflicts` and `clean` describe the whole stack
    /// squashed into one change relative to `onto`: a client resolves the
    /// conflicts on top of `onto`, commits once, and lands again.
    /// `conflicts` is empty when a changeset of the stack clashes with
    /// `onto` alone but the stack merges as a whole: the server lands no
    /// single copy carrying every member's change under one message, so
    /// the client commits `clean` itself.
    Conflicts {
        onto: ChangesetId,
        conflicts: Vec<Conflict>,
        /// Changes relative to `onto` for every path that merged cleanly.
        #[serde(default)]
        clean: BTreeMap<RepoPath, FileChange>,
    },
}

/// `POST /v1/refs/{name}/rebase-onto` (ADR 0062): the git mirror's replay
/// of Leep's unpushed lands onto commits git gained, for a git-primary ref.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebaseOntoRequest {
    /// The new base: the changeset imported from git.
    pub onto: ChangesetId,
    /// The merge base of the ref's head and `onto` the caller saw. Any other
    /// is 409: something moved, and the caller decides again.
    pub expected_base: ChangesetId,
    /// As for [`LandRequest::land_id`]: a retry of the same replay answers
    /// with the first result. Shares the ref's land ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land_id: Option<LandId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RebaseOntoResponse {
    /// The ref is at `head`. `rebased` pairs each replayed changeset with its
    /// copy, oldest first; empty when the ref only moved forward to `onto`
    /// or was already there.
    Moved {
        head: ChangesetId,
        #[serde(default)]
        rebased: Vec<(ChangesetId, ChangesetId)>,
    },
    /// As [`LandResponse::Conflicts`]: the stack squashed relative to `onto`.
    /// Nothing moved and no changeset was stored.
    Conflicts {
        onto: ChangesetId,
        conflicts: Vec<Conflict>,
        #[serde(default)]
        clean: BTreeMap<RepoPath, FileChange>,
    },
}

/// A byte range within [`SearchMatch::line`] (`end` is exclusive).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchRange {
    pub start: u32,
    pub end: u32,
}

/// One matching line. Files are searched line by line, so a match never spans
/// lines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub path: RepoPath,
    /// 1-based.
    pub line_number: u64,
    /// The line without its terminator, cut to 1024 bytes on a character
    /// boundary.
    pub line: String,
    /// Non-empty matches within `line`, in order.
    #[serde(default)]
    pub ranges: Vec<SearchRange>,
}

/// What a search looked at. Every count is a number of files unless named
/// otherwise; `files_considered` counts files in directories the index did not
/// rule out, so a pruned directory contributes only to `dirs_pruned`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchStats {
    #[serde(default)]
    pub files_considered: u64,
    /// Directories skipped because their summary lacks a required trigram.
    #[serde(default)]
    pub dirs_pruned: u64,
    /// Files skipped because their trigram set lacks a required trigram.
    #[serde(default)]
    pub files_pruned: u64,
    /// Files fetched and matched.
    #[serde(default)]
    pub files_scanned: u64,
    /// Files that are not searched: binary, not UTF-8, over 1 MiB, or symlinks.
    #[serde(default)]
    pub files_skipped: u64,
    #[serde(default)]
    pub bytes_scanned: u64,
    /// Index rows this request had to compute (a cold revision is slow once).
    #[serde(default)]
    pub blob_rows_derived: u64,
    #[serde(default)]
    pub tree_rows_derived: u64,
    /// False when the query yields no required trigram, so the files were
    /// scanned without the index.
    #[serde(default)]
    pub indexed: bool,
    /// Files without an index row that were fetched and matched directly
    /// because the index was behind (ADR 0058); omitted when 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub files_unindexed: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Matches ordered by path, then line. `truncated` is set when more matches
/// exist than were returned, or when the server's scan budget ran out first
/// (then `stats.bytes_scanned` is near the cap and the list is a prefix).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResponse {
    #[serde(default)]
    pub matches: Vec<SearchMatch>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub stats: SearchStats,
    /// Cursor for the next page (see "Pagination"); absent when the search
    /// ended and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// See [`LogResponse::answered_at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<ChangesetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<u64>,
}

#[cfg(test)]
mod tests {

    #[test]
    fn event_cursors_carry_their_epoch() {
        let c = event_cursor("ab12", 7);
        assert_eq!(c, "eab12.7");
        assert_eq!(
            parse_event_cursor(&c),
            Some(EventCursor {
                epoch: Some("ab12".into()),
                seq: 7
            })
        );
        assert_eq!(
            parse_event_cursor("e7"),
            Some(EventCursor {
                epoch: None,
                seq: 7
            })
        );
        for bad in [
            "7",
            "e",
            "e.7",
            "eab.",
            "e-1",
            "eab.x",
            "ea b.1",
            "eab.99999999999999999999999",
        ] {
            assert_eq!(parse_event_cursor(bad), None, "{bad}");
        }
    }
    use super::*;

    /// An old client's body has no `encodings`, and a new client leaves it
    /// out when it names none (ADR 0148).
    #[test]
    fn blob_batch_request_encodings_are_optional() {
        let h = crate::Hash([1; 32]);
        let old: BlobBatchRequest =
            serde_json::from_value(serde_json::json!({ "hashes": [h] })).unwrap();
        assert!(old.encodings.is_empty());
        let none = BlobBatchRequest {
            hashes: vec![h],
            max_bytes: None,
            encodings: vec![],
        };
        assert_eq!(
            serde_json::to_value(&none).unwrap(),
            serde_json::json!({ "hashes": [h] })
        );
        let zstd = BlobBatchRequest {
            encodings: vec![ENCODING_ZSTD.into()],
            ..none
        };
        assert_eq!(
            serde_json::to_value(&zstd).unwrap(),
            serde_json::json!({ "hashes": [h], "encodings": ["zstd"] })
        );
    }

    #[test]
    fn which_notices_stop_a_land() {
        let n = |level: &str, mine: &str, theirs: &str| Notice {
            item: None,
            level: level.into(),
            session: Some(1),
            principal: None,
            changeset: None,
            count: None,
            by: None,
            similarity: None,
            via: None,
            landed_on: None,
            stacked: None,
            untrusted: NoticeText {
                path: Some(mine.into()),
                other_path: Some(theirs.into()),
                ..Default::default()
            },
        };
        let changes = ["src/a.rs"];
        // Their own file is mine, whichever of mine it was paired with; a
        // scope above it is not enough.
        assert!(n("same_file", "src/a.rs", "src/a.rs").stops_land(&changes));
        assert!(n("same_file", "src", "src/a.rs").stops_land(&changes));
        assert!(!n("same_file", "src/a.rs", "src").stops_land(&changes));
        assert!(!n("same_file", "src", "src/b.rs").stops_land(&changes));
        // A claim on my file or a directory above it.
        assert!(n("claimed", "src/a.rs", "src").stops_land(&changes));
        assert!(n("claimed", "src/a.rs", "src/").stops_land(&changes));
        assert!(n("claimed", "src", "src/a.rs").stops_land(&changes));
        assert!(!n("claimed", "src", "src/b.rs").stops_land(&changes));
        assert!(!n("claimed", "src/a.rs", "sr").stops_land(&changes));
        assert!(n("possible_duplicate", "src", "src").stops_land(&changes));
        assert!(n("landed", "src", "src/a.rs").stops_land(&changes));
        assert!(!n("landed", "src", "src/b.rs").stops_land(&changes));
        let mut dup_land = n("landed", "src", "src/b.rs");
        dup_land.by = Some("task_key".into());
        assert!(dup_land.stops_land(&changes));
        // Never: near, an unknown level, a related file, no changes.
        assert!(!n("near", "src/a.rs", "src/a.rs").stops_land(&changes));
        assert!(!n("conflict", "src/a.rs", "src/a.rs").stops_land(&changes));
        let mut related = n("claimed", "src/a.rs", "src/a.rs");
        related.via = Some("related".into());
        assert!(!related.stops_land(&changes));
        assert!(!n("claimed", "src/a.rs", "src").stops_land::<&str>(&[]));
    }

    /// The land answer's `moved` and `skipped` are additive: absent when
    /// unknown, and an unknown reason reads as `other`, so an older client
    /// and server are unaffected (ADR 0135).
    #[test]
    fn land_skips_are_additive_and_open() {
        let id = ChangesetId(Hash::of_blob(b"x"));
        let ev = ChangesetId(Hash::of_blob(b"e"));
        let answer = LandAnswer {
            answer: LandResponse::Landed {
                landed: id,
                rebased: true,
                attempts: 1,
            },
            notices: vec![],
            moved: Some(false),
            skipped: Some(vec![LandSkip {
                changeset: id,
                reason: LandSkipReason::OriginalInHistory,
                evidence: Some(ev),
            }]),
            refused: None,
            session_ended: None,
        };
        let v = serde_json::to_value(&answer).unwrap();
        assert_eq!(v["moved"], false);
        assert_eq!(v["skipped"][0]["reason"], "original_in_history");
        assert_eq!(v["skipped"][0]["evidence"], ev.to_string());
        let old: LandResponse = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(old, answer.answer);
        let back: LandAnswer = serde_json::from_value(v).unwrap();
        assert_eq!(back, answer);
        let plain = serde_json::to_value(&answer.answer).unwrap();
        let without: LandAnswer = serde_json::from_value(plain).unwrap();
        assert_eq!((without.moved, without.skipped), (None, None));
        let new: LandSkip = serde_json::from_value(serde_json::json!({
            "changeset": id, "reason": "a_reason_added_later"
        }))
        .unwrap();
        assert_eq!(new.reason, LandSkipReason::Other);
        assert_eq!(new.evidence, None);
        for (r, s) in [
            (LandSkipReason::CopyInHistory, "copy_in_history"),
            (LandSkipReason::AlreadyLanded, "already_landed"),
        ] {
            assert_eq!(serde_json::to_value(r).unwrap(), s);
        }
    }

    #[test]
    fn land_check_shapes_are_stable() {
        let a = ChangesetId(Hash::of_blob(b"a"));
        let r: LandCheckRequest = serde_json::from_value(serde_json::json!({
            "changeset": a.to_string(), "target_ref": "main", "create": false
        }))
        .unwrap();
        assert_eq!(r.land.changeset, a);
        assert_eq!(r.land.create, Some(false));
        assert_eq!(r.squash, None);
        // A land request's body is a check request's.
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::to_value(&r.land).unwrap()
        );
        let squash = Changeset {
            parents: vec![a],
            author: "x".into(),
            timestamp: 1,
            message: "m".into(),
            changes: Default::default(),
            extra: Default::default(),
        };
        let r = LandCheckRequest {
            squash: Some(LandCheckSquash {
                changeset: squash,
                tip: a,
            }),
            ..r
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["squash"]["tip"], a.to_string());
        assert_eq!(serde_json::from_value::<LandCheckRequest>(v).unwrap(), r);
        // Asked for only when set, so a request without it is unchanged.
        assert!(!r.conflicts_first);
        assert!(serde_json::to_value(&r)
            .unwrap()
            .get("conflicts_first")
            .is_none());
        let first = LandCheckRequest {
            conflicts_first: true,
            ..r
        };
        let v = serde_json::to_value(&first).unwrap();
        assert_eq!(v["conflicts_first"], true);
        assert_eq!(
            serde_json::from_value::<LandCheckRequest>(v).unwrap(),
            first
        );
    }

    /// `refused` is in an answer only beside a check's conflicts, so every
    /// other answer is unchanged; a client that does not know it reads
    /// the conflicts as before.
    #[test]
    fn a_refusal_beside_conflicts_is_additive() {
        let onto = ChangesetId(Hash::of_blob(b"o"));
        let mut answer = LandAnswer {
            answer: LandResponse::Conflicts {
                onto,
                conflicts: vec![],
                clean: BTreeMap::new(),
            },
            notices: vec![],
            moved: None,
            skipped: None,
            refused: None,
            session_ended: None,
        };
        let plain = serde_json::to_value(&answer).unwrap();
        assert!(plain.get("refused").is_none());
        answer.refused = Some(LandCheckRefused {
            code: error_code::NEEDS_REVIEW.into(),
            error: "changeset x needs review: path a needs approval from any reviewer".into(),
        });
        let v = serde_json::to_value(&answer).unwrap();
        assert_eq!(v["refused"]["code"], "needs_review");
        assert_eq!(
            serde_json::from_value::<LandAnswer>(v.clone()).unwrap(),
            answer
        );
        let old: LandResponse = serde_json::from_value(v).unwrap();
        assert_eq!(old, answer.answer);
    }

    #[test]
    fn landed_copies_shapes_are_stable() {
        let a = ChangesetId(Hash::of_blob(b"a"));
        let b = ChangesetId(Hash::of_blob(b"b"));
        let r: LandedCopiesRequest = serde_json::from_value(serde_json::json!({
            "onto": a.to_string(), "changesets": [b.to_string()]
        }))
        .unwrap();
        assert_eq!(
            r,
            LandedCopiesRequest {
                onto: a,
                changesets: vec![b]
            }
        );
        assert_eq!(
            serde_json::to_value(LandedCopiesResponse {
                copies: vec![Some(a), None]
            })
            .unwrap(),
            serde_json::json!({"copies": [a.to_string(), null]})
        );
    }

    #[test]
    fn review_refs_shape_is_stable() {
        let a = ChangesetId(Hash::of_blob(b"a"));
        let r = ReviewRefsResponse {
            refs: vec![ReviewRefEntry {
                name: "review/x".into(),
                head: a,
                actor: None,
                moved_at: 7,
                paths: vec!["d/f".into()],
                count: 1,
                uncompared: 0,
                cut: false,
                reworked: None,
            }],
            pending: true,
            cut: 2,
            more: 3,
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "refs": [{"name": "review/x", "head": a.to_string(), "moved_at": 7,
                          "paths": ["d/f"], "count": 1}],
                "pending": true, "cut": 2, "more": 3
            })
        );
        assert_eq!(serde_json::from_value::<ReviewRefsResponse>(v).unwrap(), r);
        // `uncompared` and `cut` are sent when set.
        let mut e = r.refs[0].clone();
        (e.uncompared, e.cut) = (2, true);
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(
            (v["uncompared"].as_u64(), v["cut"].as_bool()),
            (Some(2), Some(true))
        );
        assert_eq!(serde_json::from_value::<ReviewRefEntry>(v).unwrap(), e);
        // An answer with nothing found may leave every field out.
        let empty: ReviewRefsResponse = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, ReviewRefsResponse::default());
    }

    #[test]
    fn rebase_onto_shapes_are_stable() {
        let a = ChangesetId(Hash::of_blob(b"a"));
        let b = ChangesetId(Hash::of_blob(b"b"));
        let r: RebaseOntoRequest = serde_json::from_value(serde_json::json!({
            "onto": a.to_string(), "expected_base": b.to_string()
        }))
        .unwrap();
        assert_eq!(r.land_id, None);
        assert_eq!(
            serde_json::to_value(&r).unwrap().as_object().unwrap().len(),
            2,
            "an absent land id is omitted"
        );
        let v = serde_json::to_value(RebaseOntoResponse::Moved {
            head: b,
            rebased: vec![(a, b)],
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "status": "moved", "head": b.to_string(),
                "rebased": [[a.to_string(), b.to_string()]]
            })
        );
        let v = serde_json::to_value(RebaseOntoResponse::Conflicts {
            onto: a,
            conflicts: vec![],
            clean: BTreeMap::new(),
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "status": "conflicts", "onto": a.to_string(), "conflicts": [], "clean": {}
            })
        );
        let back: RebaseOntoResponse = serde_json::from_value(v).unwrap();
        assert!(matches!(back, RebaseOntoResponse::Conflicts { .. }));
    }

    /// ADR 0147: the fields are left out when unset, so an older client's
    /// view is unchanged, and an older server's conflict loads.
    #[test]
    fn conflict_rename_shape_is_stable() {
        let info = FileInfo {
            path: RepoPath::new("a.txt").unwrap(),
            content: Hash::of_blob(b"a"),
            kind: FileKind::Regular,
            size: 1,
        };
        let mut c = Conflict {
            path: RepoPath::new("a.txt").unwrap(),
            base: Some(info.clone()),
            ours: None,
            theirs: Some(info),
            merged_with_markers: None,
            renamed: None,
            rename_unsearched: false,
        };
        assert!(c.deletes_against_change());
        let plain = serde_json::to_value(&c).unwrap();
        assert!(plain.get("renamed").is_none() && plain.get("rename_unsearched").is_none());
        let back: Conflict = serde_json::from_value(plain).unwrap();
        assert_eq!(back, c);
        c.renamed = Some(ConflictRename {
            to: RepoPath::new("b.txt").unwrap(),
            similarity: 87,
            exact: false,
            also: 2,
        });
        c.rename_unsearched = true;
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(
            v["renamed"],
            serde_json::json!({"to": "b.txt", "similarity": 87, "exact": false, "also": 2})
        );
        assert_eq!(v["rename_unsearched"], true);
        let back: Conflict = serde_json::from_value(v).unwrap();
        assert_eq!(back, c);
        c.renamed.as_mut().unwrap().also = 0;
        let v = serde_json::to_value(&c).unwrap();
        assert!(v["renamed"].get("also").is_none(), "{v}");
    }

    #[test]
    fn blob_upload_response_shape_is_stable() {
        let r = BlobUploadResponse { stored: 3 };
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::json!({"stored": 3})
        );
        let back: BlobUploadResponse = serde_json::from_str(r#"{"stored":3}"#).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn whoami_shape_is_stable() {
        let v = serde_json::to_value(WhoAmIResponse {
            name: Some("ci".into()),
            role: Some("write".into()),
            author: None,
            kind: None,
            checks: vec![],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(v, serde_json::json!({ "name": "ci", "role": "write" }));
        let v = serde_json::to_value(WhoAmIResponse {
            name: Some("bo".into()),
            role: Some("write".into()),
            author: Some("Bo <bo@example.com>".into()),
            kind: Some("human".into()),
            checks: vec!["clippy".into(), "test".into()],
            lineage: vec!["bo".into()],
            grants: Some(crate::agent::Grants {
                role: "write".into(),
                spawn: true,
                ..Default::default()
            }),
            expires: Some(1_900_000_000),
        })
        .unwrap();
        assert_eq!(v["lineage"], serde_json::json!(["bo"]));
        assert_eq!(
            v["grants"],
            serde_json::json!({ "role": "write", "review": false, "spawn": true })
        );
        assert_eq!(v["expires"], 1_900_000_000);
        assert_eq!(v["author"], "Bo <bo@example.com>");
        assert_eq!(v["kind"], "human");
        assert_eq!(v["checks"], serde_json::json!(["clippy", "test"]));
        let open: WhoAmIResponse =
            serde_json::from_value(serde_json::json!({ "name": null, "role": null })).unwrap();
        assert_eq!(open, WhoAmIResponse::default());
    }

    /// Notes (ADR 0098): agent-written text only under `untrusted`, the
    /// anchor's kind as `type`, absent fields omitted, and every field a
    /// client may leave out defaulted.
    #[test]
    fn note_shapes_are_stable() {
        let req: AddNoteRequest = serde_json::from_value(serde_json::json!({
            "kind": "gotcha",
            "anchor": { "type": "path", "value": "src/a.rs" },
            "title": "t"
        }))
        .unwrap();
        assert_eq!(
            (req.anchor.kind.as_str(), req.body.as_str(), req.lines),
            ("path", "", None)
        );
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            serde_json::json!({
                "kind": "gotcha",
                "anchor": { "type": "path", "value": "src/a.rs" },
                "title": "t"
            })
        );
        let e = NoteEntry {
            id: 7,
            kind: "gotcha".into(),
            trust: "agent".into(),
            endorsed_by: None,
            endorsed_at: None,
            endorsed: false,
            stale: None,
            state: "open".into(),
            principal: "ada".into(),
            anchor_type: "path".into(),
            at: None,
            lines: Some([3, 4]),
            session: None,
            created: 1,
            expires: Some(2),
            superseded_by: None,
            reported_by: None,
            bytes: 1,
            untrusted: NoteText {
                title: "t".into(),
                body: String::new(),
                anchor: "src/a.rs".into(),
                agent_model: None,
            },
            repeat: false,
        };
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            serde_json::json!({
                "id": 7, "kind": "gotcha", "trust": "agent", "state": "open",
                "principal": "ada", "anchor_type": "path", "lines": [3, 4],
                "created": 1, "expires": 2, "bytes": 1,
                "untrusted": { "title": "t", "anchor": "src/a.rs" }
            })
        );
        // A repeat's answer (ADR 0098): additive, absent unless set.
        let mut again = e.clone();
        again.repeat = true;
        assert_eq!(
            serde_json::to_value(&again).unwrap()["repeat"],
            serde_json::json!(true)
        );
        // Staleness and endorsement (the second change): additive, absent
        // when unknown or not endorsed.
        let mut endorsed = e.clone();
        endorsed.endorsed_by = Some("hugo".into());
        endorsed.endorsed_at = Some(5);
        endorsed.endorsed = true;
        endorsed.stale = Some(false);
        let v = serde_json::to_value(&endorsed).unwrap();
        assert_eq!(
            (
                &v["endorsed_by"],
                &v["endorsed_at"],
                &v["endorsed"],
                &v["stale"]
            ),
            (
                &serde_json::json!("hugo"),
                &serde_json::json!(5),
                &serde_json::json!(true),
                &serde_json::json!(false)
            )
        );
        let back: NotesResponse = serde_json::from_value(serde_json::json!({
            "notes": [{
                "id": 7, "kind": "x", "trust": "y", "state": "z", "principal": "p",
                "anchor_type": "path", "created": 1
            }]
        }))
        .unwrap();
        assert_eq!(back.notes[0].untrusted, NoteText::default());
        assert_eq!(back.next, None);
    }

    #[test]
    fn page_cursors_are_optional_and_omitted_when_absent() {
        let log: LogResponse =
            serde_json::from_value(serde_json::json!({ "entries": [] })).unwrap();
        assert_eq!(log.next, None);
        assert_eq!(
            serde_json::to_value(&log).unwrap(),
            serde_json::json!({ "entries": [] })
        );
        let log = LogResponse {
            entries: vec![],
            next: Some("abc".into()),
            answered_at: None,
            behind: None,
        };
        assert_eq!(
            serde_json::to_value(&log).unwrap(),
            serde_json::json!({ "entries": [], "next": "abc" })
        );
        let reflog: RefLogResponse =
            serde_json::from_value(serde_json::json!({ "entries": [], "next": "x" })).unwrap();
        assert_eq!(reflog.next.as_deref(), Some("x"));
        let search = SearchResponse::default();
        assert!(serde_json::to_value(&search).unwrap().get("next").is_none());
    }

    #[test]
    fn search_response_tolerates_missing_fields() {
        let r: SearchResponse = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(r.matches.is_empty() && !r.truncated);
        assert_eq!(r.stats, SearchStats::default());
        let m: SearchMatch = serde_json::from_value(serde_json::json!({
            "path": "a/b", "line_number": 3, "line": "x"
        }))
        .unwrap();
        assert!(m.ranges.is_empty());
        let v = serde_json::to_value(SearchRange { start: 1, end: 2 }).unwrap();
        assert_eq!(v, serde_json::json!({ "start": 1, "end": 2 }));
    }

    #[test]
    fn ref_log_shapes_are_stable_and_old_cas_bodies_parse() {
        let id = ChangesetId(Hash::of_blob(b"x"));
        let r: CasRefRequest = serde_json::from_value(serde_json::json!({
            "expected": null, "new": id.to_string()
        }))
        .unwrap();
        assert_eq!((r.operation, r.message), (None, None));
        // A delete, as every client has sent it: `new` is there, and null.
        let delete = serde_json::to_value(CasRefRequest {
            expected: Some(id),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(delete, serde_json::json!({ "expected": id, "new": null }));
        let r: CasRefRequest = serde_json::from_value(delete).unwrap();
        assert_eq!((r.expected, r.new), (Some(id), None));
        // Without it, or misspelled, nobody asked for a delete.
        for body in [
            serde_json::json!({ "expected": id }),
            serde_json::json!({ "expected": id, "new_id": id }),
            serde_json::json!({}),
        ] {
            let e = serde_json::from_value::<CasRefRequest>(body).unwrap_err();
            assert!(e.to_string().contains("missing field `new`"), "{e}");
        }
        let v = serde_json::to_value(CasRefRequest {
            expected: None,
            new: Some(id),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(v.as_object().unwrap().len(), 2, "unset fields are omitted");

        let e = RefLogEntry {
            seq: 4,
            name: "main".into(),
            old: Some(id),
            new: None,
            time: 1_760_000_000,
            actor: None,
            operation: "undo".into(),
            message: Some("undo of 3".into()),
            land_id: None,
            land_changeset: None,
        };
        let v = serde_json::to_value(RefLogResponse {
            entries: vec![e.clone()],
            next: None,
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({ "entries": [{
                "seq": 4, "name": "main", "old": id.to_string(), "new": null,
                "time": 1_760_000_000, "actor": null, "operation": "undo",
                "message": "undo of 3"
            }]})
        );
        let back: RefLogResponse = serde_json::from_value(v).unwrap();
        assert_eq!(back.entries, std::slice::from_ref(&e));

        // A land that named itself carries its id and changeset.
        let land = RefLogEntry {
            operation: "land".into(),
            message: None,
            new: Some(id),
            land_id: Some("00112233445566778899aabbccddeeff".parse().unwrap()),
            land_changeset: Some(id),
            ..e
        };
        let v = serde_json::to_value(&land).unwrap();
        assert_eq!(v["land_id"], "00112233445566778899aabbccddeeff");
        assert_eq!(v["land_changeset"], id.to_string());
        assert_eq!(serde_json::from_value::<RefLogEntry>(v).unwrap(), land);
    }

    #[test]
    fn request_ids_are_a_safe_charset_up_to_128_bytes() {
        for ok in ["a", "0123-abc_DEF.x", "run:7/step.2", &"x".repeat(128)] {
            assert!(valid_request_id(ok), "{ok:?}");
        }
        for bad in [
            "",
            " ",
            "with space",
            "x status=200 route=/v1/land",
            "q\"uote",
            "a=b",
            &"x".repeat(129),
            "tab\there",
            "new\nline",
            "caf\u{e9}",
            "\u{7f}",
        ] {
            assert!(!valid_request_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn prefix_shapes_are_stable() {
        let id = ChangesetId(Hash::of_blob(b"p"));
        let v = serde_json::to_value(ResolvePrefixResponse { id }).unwrap();
        assert_eq!(v, serde_json::json!({ "id": id.to_string() }));
        let amb = AmbiguousPrefixResponse {
            error: "ambiguous".into(),
            candidates: vec![id],
            truncated: false,
            code: None,
        };
        let v = serde_json::to_value(&amb).unwrap();
        assert_eq!(
            v,
            serde_json::json!({ "error": "ambiguous", "candidates": [id.to_string()], "truncated": false })
        );
        // An old client reads it as a plain error.
        let e: ErrorResponse = serde_json::from_value(v).unwrap();
        assert_eq!(e.error, "ambiguous");
        let back: AmbiguousPrefixResponse =
            serde_json::from_value(serde_json::json!({ "error": "x", "candidates": [] })).unwrap();
        assert!(!back.truncated);
    }

    #[test]
    fn tagged_enums_serialize_with_status() {
        let id = ChangesetId(Hash::of_blob(b"x"));
        let v = serde_json::to_value(LandResponse::Landed {
            landed: id,
            rebased: false,
            attempts: 1,
        })
        .unwrap();
        assert_eq!(v["status"], "landed");
        let req: LandRequest =
            serde_json::from_value(serde_json::json!({ "changeset": id.to_string() })).unwrap();
        assert_eq!(req.target_ref, "main");
        assert_eq!(req.create, None, "old clients send no create");
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(
            v.as_object().unwrap().len(),
            2,
            "an unset create is omitted"
        );
        assert_eq!(req.land_id, None, "old clients send no land id");
        let req = LandRequest {
            create: Some(false),
            ..req
        };
        assert_eq!(serde_json::to_value(&req).unwrap()["create"], false);
        let hex = "00112233445566778899aabbccddeeff";
        let req: LandRequest = serde_json::from_value(
            serde_json::json!({ "changeset": id.to_string(), "land_id": hex }),
        )
        .unwrap();
        assert_eq!(req.land_id.as_ref().unwrap().to_string(), hex);
        assert_eq!(serde_json::to_value(&req).unwrap()["land_id"], hex);
        for bad in [
            "00",
            "zz112233445566778899aabbccddeeff",
            &hex.to_uppercase(),
            &"ab".repeat(33),
        ] {
            assert!(
                serde_json::from_value::<LandRequest>(
                    serde_json::json!({ "changeset": id.to_string(), "land_id": bad }),
                )
                .is_err(),
                "{bad}"
            );
        }
    }

    /// Review requests (ADR 0086): what an old client sends is enough, an
    /// entry is the request's fields plus optional extras, and a
    /// `ChangesetInfo` from a server without `created_by` still decodes.
    #[test]
    fn review_request_shapes() {
        let id = ChangesetId(Hash::of_blob(b"c"));
        let req: CreateReviewRequest =
            serde_json::from_value(serde_json::json!({ "changeset": id.to_string() })).unwrap();
        assert_eq!(req.target_ref, "main");
        assert!(req.reviewers.is_empty() && req.message.is_empty());
        let entry: ReviewRequestEntry = serde_json::from_value(serde_json::json!({
            "id": 7, "changeset": id.to_string(), "target_ref": "main",
            "requester": "ada", "reviewers": ["rhea"], "created": 3, "state": "open",
        }))
        .unwrap();
        assert_eq!(entry.request.id, 7);
        assert_eq!((&entry.created_by, &entry.title), (&None, &None));
        assert!(entry.approved_by.is_empty() && entry.rejected_by.is_empty());
        let v = serde_json::to_value(&entry).unwrap();
        assert_eq!(v["requester"], "ada");
        assert!(v.get("request").is_none() && v.get("created_by").is_none());
        assert!(v.get("approved_by").is_none() && v.get("rejected_by").is_none());
        assert!(v.get("closed_reason").is_none() && v.get("superseded_by").is_none());
        let with = ReviewRequestEntry {
            created_by: Some(CreatedBy {
                principal: "ada".into(),
                timestamp: 4,
            }),
            title: Some("t".into()),
            approved_by: vec!["rhea".into()],
            rejected_by: vec!["bo".into()],
            closed_reason: Some(CloseReason::Superseded),
            superseded_by: Some(id),
            ..entry
        };
        assert!(v.get("outcome").is_none() && v.get("verdicts").is_none());
        // An older server sends no outcome: it is derived the same way.
        assert_eq!(with.outcome(), ReviewOutcome::Rejected);
        let with = ReviewRequestEntry {
            outcome: Some(ReviewOutcome::Rejected),
            verdicts: vec![RequestVerdict {
                unreadable: false,
                reviewer: "bo".into(),
                verdict: Verdict::Reject,
                comment: "why".into(),
                timestamp: 5,
            }],
            ..with
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["outcome"], "rejected");
        assert_eq!(
            v["verdicts"][0],
            serde_json::json!({"reviewer": "bo", "verdict": "reject", "comment": "why", "timestamp": 5})
        );
        assert_eq!(v["closed_reason"], "superseded");
        assert_eq!(v["created_by"]["principal"], "ada");
        assert_eq!(v["approved_by"][0], "rhea");
        assert_eq!(
            serde_json::from_value::<ReviewRequestEntry>(v).unwrap(),
            with
        );
        let page: ReviewRequestsResponse =
            serde_json::from_value(serde_json::json!({ "requests": [] })).unwrap();
        assert_eq!(page.next, None);
        let r: CreateReviewRequestResponse = serde_json::from_value(serde_json::json!({
            "request": serde_json::to_value(&with).unwrap()
        }))
        .unwrap();
        assert!(!r.existing);
    }

    /// The fields agents read to know what to wait for: absent from older
    /// servers (read as not known), and left out when unset.
    #[test]
    fn review_status_for_agents_shapes() {
        let old: ReviewStatusResponse = serde_json::from_value(serde_json::json!({
            "changeset": ChangesetId(Hash::of_blob(b"x")).to_string(),
            "target_ref": "main", "approved": false,
            "paths": [{ "path": "a", "rule": "pending", "owners": [], "approved_by": [] }]
        }))
        .unwrap();
        assert_eq!(old.review_required, None);
        assert!(old.paths[0].unreadable_by.is_empty());
        assert_eq!(old.paths[0].approvable, None);
        let v = serde_json::to_value(&old).unwrap();
        assert!(v.get("review_required").is_none());
        assert!(v["paths"][0].get("unreadable_by").is_none());
        assert!(v["paths"][0].get("approvable").is_none());
        let mut new = old.clone();
        new.review_required = Some(false);
        new.paths[0].unreadable_by = vec!["bo".into()];
        new.paths[0].approvable = Some(false);
        let v = serde_json::to_value(&new).unwrap();
        assert_eq!(v["review_required"], false);
        assert_eq!(v["paths"][0]["unreadable_by"], serde_json::json!(["bo"]));
        assert_eq!(v["paths"][0]["approvable"], false);
        assert_eq!(
            serde_json::from_value::<ReviewStatusResponse>(v).unwrap(),
            new
        );

        let list: ReviewRequestsResponse =
            serde_json::from_value(serde_json::json!({ "requests": [] })).unwrap();
        assert_eq!(list.me, None);
        let v = serde_json::to_value(ReviewRequestsResponse {
            me: Some("ada".into()),
            ..list
        })
        .unwrap();
        assert_eq!(v["me"], "ada");
        let verdict: RequestVerdict = serde_json::from_value(serde_json::json!({
            "reviewer": "bo", "verdict": "reject"
        }))
        .unwrap();
        assert!(!verdict.unreadable);
        assert!(serde_json::to_value(&verdict)
            .unwrap()
            .get("unreadable")
            .is_none());
        assert!(crate::version::FEATURES.contains(&FEATURE_REVIEW_REQUESTS_ME));
    }

    #[test]
    fn review_shapes() {
        let req: AddReviewRequest =
            serde_json::from_value(serde_json::json!({ "verdict": "approve" })).unwrap();
        assert_eq!(req.verdict, Verdict::Approve);
        assert_eq!(req.comment, "");
        assert_eq!((req.reviewer, req.source), (None, None));
        let e: ReviewEntry = serde_json::from_value(serde_json::json!({
            "reviewer": "a", "verdict": "withdrawn", "comment": "", "timestamp": 1,
            "source": "github:o/r#1", "via": "mirror"
        }))
        .unwrap();
        assert_eq!(e.verdict, Verdict::Withdrawn);
        assert_eq!(e.via.as_deref(), Some("mirror"));
        let plain = serde_json::to_value(ReviewEntry::from(e.review.clone())).unwrap();
        assert!(plain.get("source").is_none() && plain["reviewer"] == "a");
        assert!(serde_json::from_value::<AddReviewRequest>(
            serde_json::json!({ "verdict": "shrug" })
        )
        .is_err());
        assert_eq!(e.carried_from, None);
        assert!(plain.get("carried_from").is_none());
        let carried = ReviewEntry {
            carried_from: Some(ChangesetId(Hash::of_blob(b"x"))),
            ..e.clone()
        };
        let v = serde_json::to_value(&carried).unwrap();
        assert_eq!(serde_json::from_value::<ReviewEntry>(v).unwrap(), carried);
        let v: ReviewsResponse =
            serde_json::from_value(serde_json::json!({ "reviews": [] })).unwrap();
        assert_eq!(v.via, None);
        // Before on_refs and taken_back existed.
        let r: AddReviewResponse = serde_json::from_value(serde_json::json!({
            "reviewer": "a", "verdict": "approve"
        }))
        .unwrap();
        assert!(r.on_refs.is_empty() && r.taken_back.is_empty());
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 2, "empty lists are omitted");
        let s: ReviewStatusResponse = serde_json::from_value(serde_json::json!({
            "changeset": ChangesetId(Hash::of_blob(b"x")).to_string(),
            "target_ref": "main", "approved": false, "paths": []
        }))
        .unwrap();
        assert!(s.on_refs.is_empty());
        let p: PathReview = serde_json::from_value(serde_json::json!({
            "path": "a", "rule": "owner", "owners": [], "approved_by": []
        }))
        .unwrap();
        assert!(p.rejected_by.is_empty());
    }

    #[test]
    fn signatures_response_without_via_parses() {
        let v: SignaturesResponse =
            serde_json::from_value(serde_json::json!({ "signatures": [], "verified": true }))
                .unwrap();
        assert_eq!(v.via, None);
    }

    #[test]
    fn last_change_response_without_concurrent_parses() {
        let id = ChangesetId(Hash::of_blob(b"z"));
        let cs = Changeset {
            parents: vec![],
            author: "a".into(),
            timestamp: 1,
            message: "m".into(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        let info = ChangesetInfo {
            id,
            changeset: cs,
            generation: 1,
            root_tree: Hash::of_blob(b"t"),
            path_at: None,
            renamed: None,
            created_by: None,
        };
        let mut v = serde_json::json!({ "path": "src", "changeset": info });
        let r: LastChangeResponse = serde_json::from_value(v.clone()).unwrap();
        assert!(r.concurrent.is_empty());
        assert_eq!(r.changeset.id, id);
        v["concurrent"] = serde_json::json!([id]);
        let r: LastChangeResponse = serde_json::from_value(v).unwrap();
        assert_eq!(r.concurrent, [id]);
    }

    #[test]
    fn blame_response_without_changesets_still_parses() {
        let v: BlameResponse =
            serde_json::from_value(serde_json::json!({ "path": "a", "lines": [] })).unwrap();
        assert!(v.changesets.is_empty());
    }

    #[test]
    fn log_summary_is_a_projection_of_the_full_entry() {
        let mut changes = BTreeMap::new();
        for p in ["a/b.rs", "c"] {
            changes.insert(RepoPath::new(p).unwrap(), FileChange::Delete);
        }
        let info = ChangesetInfo {
            id: ChangesetId(Hash::of_blob(b"id")),
            changeset: Changeset {
                parents: vec![ChangesetId(Hash::of_blob(b"p"))],
                author: "Ann".into(),
                timestamp: 7,
                message: "subject\n\nbody\n".into(),
                changes,
                extra: BTreeMap::from([
                    ("agent.model".into(), "m".into()),
                    ("git.commit".into(), "c".into()),
                ]),
            },
            generation: 3,
            root_tree: Hash::of_blob(b"t"),
            path_at: Some(RepoPath::new("a/b.rs").unwrap()),
            renamed: None,
            created_by: None,
        };
        let s = LogSummaryEntry::from(&info);
        assert_eq!(s, LogSummaryEntry::from(info.clone()));
        let full = serde_json::to_value(&info).unwrap();
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({
                "id": full["id"],
                "parents": full["changeset"]["parents"],
                "author": "Ann",
                "timestamp": 7,
                "message_first_line": "subject",
                "agent": { "agent.model": "m" },
                "files_changed": 2,
                "generation": 3,
                "root_tree": full["root_tree"],
                "path_at": "a/b.rs",
            })
        );
        let mut info2 = info.clone();
        info2.changeset.message = String::new();
        assert_eq!(LogSummaryEntry::from(&info2).message_first_line, "");
        // `agent` may be left out.
        let mut v = serde_json::to_value(&s).unwrap();
        v.as_object_mut().unwrap().remove("agent");
        let back: LogSummaryEntry = serde_json::from_value(v).unwrap();
        assert!(back.agent.is_empty());

        let log = LogResponse {
            entries: vec![info],
            next: Some("c".into()),
            answered_at: None,
            behind: Some(2),
        };
        let sum = LogSummaryResponse::from(log);
        assert_eq!(sum.entries, [s]);
        assert_eq!((sum.next.as_deref(), sum.behind), (Some("c"), Some(2)));

        assert_eq!(LogFields::parse("full").unwrap(), LogFields::Full);
        assert_eq!(LogFields::parse("summary").unwrap(), LogFields::Summary);
        assert!(LogFields::parse("Summary").is_err());
        assert!(LogFields::parse("").is_err());
    }

    #[test]
    fn indexing_fields_are_additive() {
        let id = ChangesetId(Hash::of_blob(b"z"));
        // Older bodies decode, and the new fields are omitted when unset.
        let log: LogResponse =
            serde_json::from_value(serde_json::json!({ "entries": [] })).unwrap();
        assert_eq!((log.answered_at, log.behind), (None, None));
        let log = LogResponse {
            entries: vec![],
            next: None,
            answered_at: Some(id),
            behind: Some(7),
        };
        assert_eq!(
            serde_json::to_value(&log).unwrap(),
            serde_json::json!({ "entries": [], "answered_at": id.to_string(), "behind": 7 })
        );
        let err = ErrorResponse::new("x");
        assert_eq!(
            serde_json::to_value(&err).unwrap(),
            serde_json::json!({ "error": "x" })
        );
        let err = ErrorResponse {
            error: "indexing: ...".into(),
            indexing: Some(IndexingInfo {
                kind: "history-tree-v4".into(),
                behind: 5210,
                retry_after_ms: 4000,
            }),
            code: Some(error_code::INDEXING.into()),
            request_id: None,
            land: None,
            retry: None,
        };
        assert_eq!(
            serde_json::to_value(&err).unwrap(),
            serde_json::json!({
                "error": "indexing: ...",
                "indexing": { "kind": "history-tree-v4", "behind": 5210, "retry_after_ms": 4000 },
                "code": "indexing"
            })
        );
        let land_id: LandId = "00112233445566778899aabbccddeeff".parse().unwrap();
        let mut reused = ErrorResponse::new("x").with_code(error_code::LAND_ID_REUSED);
        reused.land = Some(Box::new(LandRefusal {
            land_id: land_id.clone(),
            changeset: id,
            landed: None,
        }));
        let v = serde_json::to_value(&reused).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "error": "x",
                "code": "land_id_reused",
                "land": { "land_id": land_id.to_string(), "changeset": id.to_string() }
            })
        );
        assert_eq!(serde_json::from_value::<ErrorResponse>(v).unwrap(), reused);
        let mut with_id = ErrorResponse::new("x").with_code(error_code::NOT_FOUND);
        with_id.request_id = Some("r-1".into());
        assert_eq!(
            serde_json::to_value(&with_id).unwrap(),
            serde_json::json!({ "error": "x", "code": "not_found", "request_id": "r-1" })
        );
        let old: ErrorResponse =
            serde_json::from_value(serde_json::json!({ "error": "e" })).unwrap();
        assert_eq!(old.indexing, None);
        assert_eq!(old.code, None);
        assert_eq!(
            old.retry, None,
            "an older server's 409 says nothing either way"
        );
        for retry in [true, false] {
            let mut lost = ErrorResponse::new("x").with_code(error_code::CAS_LOST);
            lost.retry = Some(retry);
            let v = serde_json::to_value(&lost).unwrap();
            assert_eq!(
                v,
                serde_json::json!({ "error": "x", "code": "cas_lost", "retry": retry })
            );
            assert_eq!(serde_json::from_value::<ErrorResponse>(v).unwrap(), lost);
        }
        assert_eq!(
            serde_json::to_value(ErrorResponse::new("x").with_code(error_code::CAS_LOST)).unwrap(),
            serde_json::json!({ "error": "x", "code": "cas_lost" })
        );
        let stats = SearchStats::default();
        assert!(serde_json::to_value(&stats)
            .unwrap()
            .get("files_unindexed")
            .is_none());
        let stats = SearchStats {
            files_unindexed: 3,
            ..SearchStats::default()
        };
        assert_eq!(serde_json::to_value(&stats).unwrap()["files_unindexed"], 3);
    }

    #[test]
    fn blame_summaries_round_trip_keyed_by_id() {
        let id = ChangesetId(Hash::of_blob(b"y"));
        let r = BlameResponse {
            path: RepoPath::new("a").unwrap(),
            lines: vec![],
            changesets: BTreeMap::from([(
                id,
                ChangesetSummary {
                    author: "x".into(),
                    timestamp: 3,
                    message_first_line: "m".into(),
                    agent: BTreeMap::from([("agent.model".into(), "m1".into())]),
                },
            )]),
            answered_at: None,
            behind: None,
            cut: None,
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v["changesets"][id.to_string()]["agent"]["agent.model"],
            "m1"
        );
        // A complete blame has no `cut`, as from an older server.
        assert!(v.get("cut").is_none());
        assert_eq!(serde_json::from_value::<BlameResponse>(v).unwrap(), r);
        let cut = BlameResponse {
            cut: Some(BlameCut {
                reason: BlameCut::TOO_LARGE.into(),
                at: vec![id],
            }),
            ..r
        };
        let v = serde_json::to_value(&cut).unwrap();
        assert_eq!(v["cut"]["reason"], "too_large");
        assert_eq!(v["cut"]["at"][0], id.to_string());
        assert_eq!(serde_json::from_value::<BlameResponse>(v).unwrap(), cut);
    }

    #[test]
    fn diff_response_without_renames_keeps_its_old_shape() {
        let old: DiffResponse =
            serde_json::from_value(serde_json::json!({ "entries": [] })).unwrap();
        assert!(old.renames.is_empty() && !old.renames_truncated);
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            serde_json::json!({ "entries": [] })
        );
        let r = RenameEntry {
            from: RepoPath::new("a").unwrap(),
            to: RepoPath::new("b").unwrap(),
            similarity: 90,
            exact: false,
        };
        let new = DiffResponse {
            renames: vec![r],
            renames_truncated: true,
            ..old
        };
        let v = serde_json::to_value(&new).unwrap();
        assert_eq!(v["renames"][0]["to"], "b");
        assert_eq!(v["renames_truncated"], true);
        assert_eq!(serde_json::from_value::<DiffResponse>(v).unwrap(), new);
    }

    #[test]
    fn files_and_diff_pages_add_only_an_optional_next() {
        // Old bodies decode, and an unpaged answer keeps the old shape.
        let files: FilesResponse =
            serde_json::from_value(serde_json::json!({ "files": [] })).unwrap();
        assert_eq!(files.next, None);
        assert_eq!(
            serde_json::to_value(&files).unwrap(),
            serde_json::json!({ "files": [] })
        );
        let diff: DiffResponse =
            serde_json::from_value(serde_json::json!({ "entries": [] })).unwrap();
        assert_eq!(diff.next, None);
        assert_eq!(
            serde_json::to_value(&diff).unwrap(),
            serde_json::json!({ "entries": [] })
        );

        let files = FilesResponse {
            next: Some("c".into()),
            ..files
        };
        let v = serde_json::to_value(&files).unwrap();
        assert_eq!(v, serde_json::json!({ "files": [], "next": "c" }));
        assert_eq!(serde_json::from_value::<FilesResponse>(v).unwrap(), files);
        let diff = DiffResponse {
            next: Some("d".into()),
            ..diff
        };
        let v = serde_json::to_value(&diff).unwrap();
        assert_eq!(v, serde_json::json!({ "entries": [], "next": "d" }));
        assert_eq!(serde_json::from_value::<DiffResponse>(v).unwrap(), diff);
    }

    /// The `/v1` rule (CLAUDE.md): fields are only added, with
    /// `#[serde(default)]`. These fixtures are shaped like the first
    /// servers' answers; if one stops decoding, a field was added without
    /// a default (or renamed or removed).
    mod compat {
        use super::*;
        use serde_json::{json, Value};

        fn id(s: &str) -> String {
            ChangesetId(Hash::of_blob(s.as_bytes())).to_string()
        }

        /// A `ChangesetInfo` as the oldest servers sent it: no `path_at`,
        /// no `renamed`, and a changeset with no `extra`.
        fn old_info() -> Value {
            json!({
                "id": id("c1"),
                "changeset": {
                    "parents": [id("c0")],
                    "author": "dev",
                    "timestamp": 1_700_000_000,
                    "message": "m",
                    "changes": {
                        "a.txt": { "modify": {
                            "content": Hash::of_blob(b"x").to_string(),
                            "kind": "regular", "size": 1 } },
                        "b.txt": "delete"
                    }
                },
                "generation": 2,
                "root_tree": Hash::of_blob(b"t").to_string()
            })
        }

        fn keys(v: &Value) -> Vec<&str> {
            v.as_object().unwrap().keys().map(String::as_str).collect()
        }

        fn assert_has(v: &Value, frozen: &[&str], what: &str) {
            for k in frozen {
                assert!(
                    v.get(*k).is_some(),
                    "{what} lost frozen /v1 field {k:?}; has {:?}",
                    keys(v)
                );
            }
        }

        #[test]
        fn old_changeset_info_and_log_decode() {
            let info: ChangesetInfo = serde_json::from_value(old_info()).unwrap();
            assert_eq!(info.generation, 2);
            assert_eq!(info.changeset.changes.len(), 2);
            assert!(info.changeset.extra.is_empty());
            assert!(info.path_at.is_none() && info.renamed.is_none());

            let log: LogResponse =
                serde_json::from_value(json!({ "entries": [old_info(), old_info()] })).unwrap();
            assert_eq!(log.entries.len(), 2);
            assert!(log.next.is_none() && log.answered_at.is_none() && log.behind.is_none());
            let empty: LogResponse = serde_json::from_value(json!({ "entries": [] })).unwrap();
            assert!(empty.entries.is_empty());
        }

        #[test]
        fn old_land_shapes_decode() {
            let onto = id("onto");
            let landed: LandResponse = serde_json::from_value(
                json!({ "status": "landed", "landed": id("l"), "rebased": true, "attempts": 3 }),
            )
            .unwrap();
            assert!(matches!(landed, LandResponse::Landed { attempts: 3, .. }));
            // Before `clean` existed a conflict answer had only these.
            let conflicts: LandResponse = serde_json::from_value(json!({
                "status": "conflicts", "onto": onto,
                "conflicts": [{ "path": "a.txt", "base": null, "ours": null, "theirs": null }]
            }))
            .unwrap();
            match conflicts {
                LandResponse::Conflicts {
                    conflicts, clean, ..
                } => {
                    assert_eq!(conflicts.len(), 1);
                    assert!(clean.is_empty());
                    assert!(conflicts[0].merged_with_markers.is_none());
                }
                other => panic!("wrong variant: {other:?}"),
            }
            let req: LandRequest = serde_json::from_value(json!({ "changeset": id("c") })).unwrap();
            assert_eq!(req.target_ref, "main");
        }

        #[test]
        fn frozen_field_names_survive_serialization() {
            let mut info: ChangesetInfo = serde_json::from_value(old_info()).unwrap();
            info.path_at = Some(RepoPath::new("a.txt").unwrap());
            info.renamed = Some(RenameEntry {
                from: RepoPath::new("b.txt").unwrap(),
                to: RepoPath::new("a.txt").unwrap(),
                similarity: 100,
                exact: true,
            });
            let v = serde_json::to_value(&info).unwrap();
            assert_has(
                &v,
                &[
                    "id",
                    "changeset",
                    "generation",
                    "root_tree",
                    "path_at",
                    "renamed",
                ],
                "ChangesetInfo",
            );
            assert_has(
                &v["changeset"],
                &[
                    "parents",
                    "author",
                    "timestamp",
                    "message",
                    "changes",
                    "extra",
                ],
                "Changeset",
            );
            assert_has(
                &v["renamed"],
                &["from", "to", "similarity", "exact"],
                "RenameEntry",
            );
            assert_has(
                &v["changeset"]["changes"]["a.txt"]["modify"],
                &["content", "kind", "size"],
                "FileChange::Modify",
            );

            let log = LogResponse {
                entries: vec![info],
                next: Some("n".into()),
                answered_at: Some(ChangesetId(Hash::of_blob(b"a"))),
                behind: Some(1),
            };
            let v = serde_json::to_value(&log).unwrap();
            assert_has(
                &v,
                &["entries", "next", "answered_at", "behind"],
                "LogResponse",
            );
            assert_eq!(serde_json::from_value::<LogResponse>(v).unwrap(), log);

            let landed = serde_json::to_value(LandResponse::Landed {
                landed: ChangesetId(Hash::of_blob(b"l")),
                rebased: false,
                attempts: 1,
            })
            .unwrap();
            assert_has(
                &landed,
                &["status", "landed", "rebased", "attempts"],
                "Landed",
            );
            assert_eq!(landed["status"], "landed");

            let conflicts = serde_json::to_value(LandResponse::Conflicts {
                onto: ChangesetId(Hash::of_blob(b"o")),
                conflicts: vec![],
                clean: BTreeMap::new(),
            })
            .unwrap();
            assert_has(
                &conflicts,
                &["status", "onto", "conflicts", "clean"],
                "Conflicts",
            );
            assert_eq!(conflicts["status"], "conflicts");

            let req = serde_json::to_value(LandRequest {
                changeset: ChangesetId(Hash::of_blob(b"c")),
                target_ref: "main".into(),
                create: Some(true),
                land_id: None,
            })
            .unwrap();
            assert_has(&req, &["changeset", "target_ref", "create"], "LandRequest");
        }

        /// For one type: `old` (the shape before `added` existed) still
        /// decodes, and the same JSON with `added` decodes and serializes
        /// back under the same names and values. `omitted` is whether the
        /// old shape reserializes without the added names, which is what
        /// keeps old clients decoding new servers' answers.
        fn check_added<T>(what: &str, old: Value, added: &[(&str, Value)], omitted: bool)
        where
            T: Serialize + serde::de::DeserializeOwned,
        {
            let decoded: T = serde_json::from_value(old.clone())
                .unwrap_or_else(|e| panic!("old {what} no longer decodes: {e}"));
            if omitted {
                let back = serde_json::to_value(&decoded).unwrap();
                for (k, _) in added {
                    assert!(back.get(*k).is_none(), "{what} writes unset {k:?}");
                }
            }
            let mut full = old;
            for (k, v) in added {
                full[*k] = v.clone();
            }
            let decoded: T = serde_json::from_value(full)
                .unwrap_or_else(|e| panic!("{what} with added fields fails: {e}"));
            let back = serde_json::to_value(&decoded).unwrap();
            for (k, v) in added {
                assert_eq!(back.get(*k), Some(v), "{what} renamed or lost field {k:?}");
            }
        }

        fn land_id_json() -> Value {
            json!("0123456789abcdef0123456789abcdef")
        }

        #[test]
        fn fields_added_later_decode_when_absent_and_keep_their_names() {
            let created_by = json!({ "principal": "alice", "timestamp": 1_700_000_001 });
            let c = || json!(id("c"));

            check_added::<ChangesetInfo>(
                "ChangesetInfo",
                old_info(),
                &[
                    ("path_at", json!("a.txt")),
                    (
                        "renamed",
                        json!({ "from": "b.txt", "to": "a.txt", "similarity": 100, "exact": true }),
                    ),
                    ("created_by", created_by.clone()),
                ],
                true,
            );
            check_added::<LandRequest>(
                "LandRequest",
                json!({ "changeset": id("c") }),
                &[("create", json!(false)), ("land_id", land_id_json())],
                true,
            );
            check_added::<RebaseOntoRequest>(
                "RebaseOntoRequest",
                json!({ "onto": id("o"), "expected_base": id("b") }),
                &[("land_id", land_id_json())],
                true,
            );
            check_added::<LandRefusal>(
                "LandRefusal",
                json!({ "land_id": land_id_json(), "changeset": id("c") }),
                &[("landed", c())],
                true,
            );
            check_added::<ErrorResponse>(
                "ErrorResponse",
                json!({ "error": "boom" }),
                &[
                    (
                        "indexing",
                        json!({ "kind": "history-tree-v4", "behind": 3, "retry_after_ms": 500 }),
                    ),
                    ("code", json!("land_id_reused")),
                    ("request_id", json!("r-1")),
                    (
                        "land",
                        json!({ "land_id": land_id_json(), "changeset": id("c") }),
                    ),
                ],
                true,
            );
            check_added::<ReadyResponse>(
                "ReadyResponse",
                json!({ "status": "ok" }),
                &[
                    (
                        "failed",
                        json!([{ "store": "meta", "reason": "unavailable" }]),
                    ),
                    ("features", json!([FEATURE_LAND_ID])),
                ],
                true,
            );
            check_added::<WhoAmIResponse>(
                "WhoAmIResponse",
                json!({ "name": "alice", "role": "write" }),
                &[("author", json!("Alice <a@example.com>"))],
                true,
            );
            check_added::<PathReview>(
                "PathReview",
                json!({ "path": "a.txt", "rule": "owner", "owners": ["rhea"],
                        "approved_by": ["rhea"] }),
                &[("rejected_by", json!(["bob"])), ("carried_from", c())],
                false,
            );
            check_added::<ReviewEntry>(
                "ReviewEntry",
                json!({ "reviewer": "rhea", "verdict": "approve", "comment": "ok",
                        "timestamp": 1_700_000_000 }),
                &[("source", json!("ci")), ("via", json!("agent-token"))],
                true,
            );
            check_added::<ReviewsResponse>(
                "ReviewsResponse",
                json!({ "reviews": [] }),
                &[("via", c())],
                false,
            );
            check_added::<SignaturesResponse>(
                "SignaturesResponse",
                json!({ "signatures": [], "verified": true }),
                &[("via", c())],
                false,
            );
            check_added::<AddReviewRequest>(
                "AddReviewRequest",
                json!({ "verdict": "approve" }),
                &[
                    ("comment", json!("fine")),
                    ("reviewer", json!("rhea")),
                    ("source", json!("ci")),
                ],
                false,
            );
            check_added::<CreateReviewRequest>(
                "CreateReviewRequest",
                json!({ "changeset": id("c") }),
                &[
                    ("target_ref", json!("leep-main")),
                    ("reviewers", json!(["rhea"])),
                    ("message", json!("please")),
                ],
                false,
            );
            check_added::<ReviewRequestEntry>(
                "ReviewRequestEntry",
                json!({ "id": 1, "changeset": id("c"), "target_ref": "main",
                        "requester": "dee", "created": 1_700_000_000, "state": "open" }),
                &[
                    ("reviewers", json!(["rhea"])),
                    ("message", json!("please")),
                    ("closed", json!(1_700_000_100)),
                    ("landed_as", c()),
                    ("created_by", created_by),
                    ("title", json!("first line")),
                ],
                false,
            );
            check_added::<ReviewRequestsResponse>(
                "ReviewRequestsResponse",
                json!({ "requests": [] }),
                &[("next", json!(7))],
                true,
            );
            check_added::<CreateReviewRequestResponse>(
                "CreateReviewRequestResponse",
                json!({ "request": { "id": 1, "changeset": id("c"), "target_ref": "main",
                        "requester": "dee", "created": 1_700_000_000, "state": "open" } }),
                &[("existing", json!(true))],
                false,
            );
            check_added::<CasRefRequest>(
                "CasRefRequest",
                json!({ "expected": null, "new": id("c") }),
                &[("operation", json!("cas")), ("message", json!("why"))],
                true,
            );
            check_added::<LogSummaryEntry>(
                "LogSummaryEntry",
                json!({ "id": id("c1"), "parents": [], "author": "dev",
                        "timestamp": 1, "message_first_line": "m", "files_changed": 1,
                        "generation": 1, "root_tree": Hash::of_blob(b"t").to_string() }),
                &[
                    ("agent", json!({ "agent.model": "m" })),
                    ("path_at", json!("a.txt")),
                    (
                        "renamed",
                        json!({ "from": "b.txt", "to": "a.txt", "similarity": 90, "exact": false }),
                    ),
                ],
                false,
            );
            check_added::<DiffResponse>(
                "DiffResponse",
                json!({ "entries": [] }),
                &[
                    (
                        "renames",
                        json!([{ "from": "b.txt", "to": "a.txt", "similarity": 100, "exact": true }]),
                    ),
                    ("renames_truncated", json!(true)),
                    ("next", json!("n")),
                ],
                true,
            );
        }

        /// ADR 0089: how a verdict carried, why one did not, and what a
        /// request changes; ADR 0092: a path's `carry` rule. Absent fields
        /// decode empty and are not written.
        #[test]
        fn carry_fields_added_later_decode_when_absent_and_keep_their_names() {
            check_added::<PathReview>(
                "PathReview",
                json!({ "path": "a.txt", "rule": "owner", "owners": [],
                        "approved_by": ["rhea"] }),
                &[
                    ("carried_from", json!(id("x"))),
                    ("carried_rule", json!("rebased")),
                    ("carry", json!("identical")),
                ],
                true,
            );
            check_added::<ReviewStatusResponse>(
                "ReviewStatusResponse",
                json!({ "changeset": id("y"), "target_ref": "main", "approved": false,
                        "paths": [] }),
                &[
                    ("on_refs", json!(["main"])),
                    (
                        "origins",
                        json!([{ "from": id("x"),
                                 "reviews": [{ "reviewer": "rhea", "verdict": "approve" }],
                                 "carried": false, "differs": ["a.txt"] }]),
                    ),
                    ("refused", json!("src/OWNERS: \"carry identically\"")),
                ],
                true,
            );
            check_added::<OriginStatus>(
                "OriginStatus",
                json!({ "from": id("x"), "reviews": [], "carried": true }),
                &[
                    ("differs", json!(["a.txt"])),
                    ("reason", json!("it is a merge")),
                    (
                        "not_counted",
                        json!([{ "reviewer": "ana", "reason": "it is their own" }]),
                    ),
                ],
                true,
            );
            check_added::<ReviewRequestEntry>(
                "ReviewRequestEntry",
                json!({ "id": 1, "changeset": id("c"), "target_ref": "main",
                        "requester": "dee", "created": 1_700_000_000, "state": "open" }),
                &[
                    ("approved_by", json!(["rhea"])),
                    ("rejected_by", json!(["bo"])),
                    ("paths", json!(["a.txt", "b/c.rs"])),
                    ("changed", json!(3)),
                ],
                true,
            );
        }

        /// Which `OWNERS` files a path's owners come from, and what made a
        /// path identical-only: absent fields decode empty and are not
        /// written.
        #[test]
        fn owners_sources_added_later_decode_when_absent_and_keep_their_names() {
            check_added::<PathReview>(
                "PathReview",
                json!({ "path": "src/a.rs", "rule": "pending", "owners": ["rhea"],
                        "approved_by": [] }),
                &[
                    ("owners_files", json!(["src/OWNERS", "OWNERS"])),
                    ("carry_source", json!("src/OWNERS")),
                ],
                true,
            );
        }

        /// `/v1/sessions` (ADR 0095): the smallest bodies decode, and the
        /// names written out are part of `/v1` from now on.
        #[test]
        fn session_shapes_are_frozen() {
            let req: DeclareSessionRequest =
                serde_json::from_value(json!({ "session": "s-1" })).unwrap();
            assert_eq!(req.session, "s-1");
            assert!(req.title.is_none() && req.scope.is_none() && req.claims.is_none());
            let full = DeclareSessionRequest {
                session: "s-1".into(),
                title: Some("t".into()),
                approach: Some("a".into()),
                task_key: Some("L-1".into()),
                target_ref: Some("main".into()),
                base: Some(ChangesetId(Hash::of_blob(b"b"))),
                agent_model: Some("m".into()),
                scope: Some(vec!["src".into()]),
                claims: Some(vec![]),
            };
            let v = serde_json::to_value(&full).unwrap();
            assert_has(
                &v,
                &[
                    "session",
                    "title",
                    "approach",
                    "task_key",
                    "target_ref",
                    "base",
                    "agent_model",
                    "scope",
                    "claims",
                ],
                "DeclareSessionRequest",
            );
            let entry = json!({
                "id": 3, "principal": "ada", "session": "s-1",
                "origin": "inferred", "state": "active",
                "created": 1, "last_seen": 2
            });
            let e: SessionEntry = serde_json::from_value(entry).unwrap();
            assert!(e.untrusted.title.is_empty() && e.scope.is_empty() && e.expires.is_none());
            let back = serde_json::to_value(&e).unwrap();
            assert_has(
                &back,
                &[
                    "id",
                    "principal",
                    "session",
                    "untrusted",
                    "origin",
                    "state",
                    "created",
                    "last_seen",
                    "scope",
                    "claims",
                    "touched",
                ],
                "SessionEntry",
            );
            assert_has(&back["untrusted"], &["title", "approach"], "SessionText");
            for absent in [
                "agent_model",
                "task_key",
                "head",
                "ended",
                "landed_as",
                "expires",
            ] {
                assert!(back.get(absent).is_none(), "{absent} omitted when absent");
            }
            let r: SessionsResponse =
                serde_json::from_value(json!({ "sessions": [back.clone()] })).unwrap();
            assert_eq!(r.sessions, std::slice::from_ref(&e));
            assert!(serde_json::to_value(&r).unwrap().get("next").is_none());
            let d: DeclareSessionResponse =
                serde_json::from_value(json!({ "session": back })).unwrap();
            assert!(!d.created);
        }

        /// Notices (ADR 0096) are additive: old bodies decode without them,
        /// none is written when there are none, a land answer keeps its
        /// shape with them beside it, and an old client reading
        /// `LandResponse` ignores them.
        #[test]
        fn notices_are_additive() {
            let id = ChangesetId(Hash::of_blob(b"n"));
            let c: CreateChangesetResponse = serde_json::from_value(json!({ "id": id })).unwrap();
            assert!(c.notices.is_empty());
            assert_eq!(serde_json::to_value(&c).unwrap(), json!({ "id": id }));
            let n = Notice {
                item: None,
                level: "same_file".into(),
                session: Some(4),
                principal: Some("bo".into()),
                changeset: None,
                count: None,
                by: None,
                similarity: None,
                via: None,
                landed_on: None,
                stacked: None,
                untrusted: NoticeText {
                    title: "t".into(),
                    path: Some("src/a.rs".into()),
                    other_path: Some("src/a.rs".into()),
                    task_key: None,
                    paths: Vec::new(),
                },
            };
            let v = serde_json::to_value(&n).unwrap();
            assert_has(
                &v,
                &["level", "session", "principal", "untrusted"],
                "Notice",
            );
            for absent in ["changeset", "count", "by", "similarity", "via"] {
                assert!(v.get(absent).is_none(), "{absent}");
            }
            let small: Notice = serde_json::from_value(json!({ "level": "near" })).unwrap();
            assert!(small.session.is_none() && small.untrusted.title.is_empty());
            assert!(small.via.is_none(), "an old body has no `via`");
            let land = LandAnswer {
                answer: LandResponse::Landed {
                    landed: id,
                    rebased: false,
                    attempts: 1,
                },
                notices: vec![n.clone()],
                moved: None,
                skipped: None,
                refused: None,
                session_ended: None,
            };
            let lv = serde_json::to_value(&land).unwrap();
            assert_eq!(lv["status"], "landed");
            assert_eq!(lv["notices"][0]["level"], "same_file");
            let old: LandResponse = serde_json::from_value(lv.clone()).unwrap();
            assert_eq!(old, land.answer);
            let back: LandAnswer = serde_json::from_value(lv).unwrap();
            assert_eq!(back, land);
            let plain = serde_json::to_value(&land.answer).unwrap();
            let without: LandAnswer = serde_json::from_value(plain.clone()).unwrap();
            assert!(without.notices.is_empty());
            assert_eq!(
                serde_json::to_value(LandAnswer {
                    answer: land.answer.clone(),
                    notices: vec![],
                    moved: None,
                    skipped: None,
                    refused: None,
                    session_ended: None,
                })
                .unwrap(),
                plain
            );
            // A conflicts answer, with its clean changes, round-trips the
            // same: the flattened envelope keeps every field of the answer.
            let content = Hash::of_blob(b"c");
            let conflicts = LandAnswer {
                answer: LandResponse::Conflicts {
                    onto: id,
                    conflicts: vec![Conflict {
                        path: RepoPath::new("src/a.rs").unwrap(),
                        base: None,
                        ours: None,
                        theirs: None,
                        merged_with_markers: Some("<<<<<<<\n=======\n>>>>>>>\n".into()),
                        renamed: None,
                        rename_unsearched: false,
                    }],
                    clean: [(
                        RepoPath::new("src/b.rs").unwrap(),
                        FileChange::Modify {
                            content,
                            kind: FileKind::Regular,
                            size: 1,
                        },
                    )]
                    .into(),
                },
                notices: vec![n.clone()],
                moved: None,
                skipped: None,
                refused: None,
                session_ended: None,
            };
            let cv = serde_json::to_value(&conflicts).unwrap();
            assert_eq!(cv["status"], "conflicts");
            let old: LandResponse = serde_json::from_value(cv.clone()).unwrap();
            assert_eq!(old, conflicts.answer);
            let back: LandAnswer = serde_json::from_value(cv).unwrap();
            assert_eq!(back, conflicts);
            let r: SessionsResponse = serde_json::from_value(json!({ "sessions": [] })).unwrap();
            assert!(r.notices.is_empty());
            let o: OverlapsResponse =
                serde_json::from_value(json!({ "session": 3, "overlaps": [v] })).unwrap();
            assert_eq!(o.overlaps, vec![n]);
            let e: NoticesResponse = serde_json::from_value(json!({})).unwrap();
            assert!(e.notices.is_empty());
        }

        /// `/v1/context` (ADR 0097): the smallest bodies decode, the names
        /// written out are part of `/v1` from now on, and agent-written
        /// text sits under `untrusted`.
        #[test]
        fn context_shapes_are_frozen() {
            let req: ContextRequest = serde_json::from_value(json!({ "task": "t" })).unwrap();
            assert_eq!(req.task, "t");
            assert!(req.paths.is_empty() && req.target_ref.is_none() && req.budget_bytes.is_none());
            let full = ContextRequest {
                task: "t".into(),
                paths: vec!["src".into()],
                target_ref: Some("main".into()),
                session: Some("s-1".into()),
                task_key: Some("K-1".into()),
                budget_bytes: Some(4096),
            };
            let v = serde_json::to_value(&full).unwrap();
            assert_has(
                &v,
                &[
                    "task",
                    "paths",
                    "ref",
                    "session",
                    "task_key",
                    "budget_bytes",
                ],
                "ContextRequest",
            );
            let id = ChangesetId(Hash::of_blob(b"c"));
            let pack: ContextPack = serde_json::from_value(json!({
                "ref": "main", "head": id, "budget_bytes": 1024, "bytes": 0
            }))
            .unwrap();
            assert!(pack.files.is_empty() && pack.ref_health.is_none() && pack.omitted.is_empty());
            assert!(pack.notes.is_empty(), "older servers send no notes");
            let text = ContextText {
                path: Some("src/a.rs".into()),
                ..Default::default()
            };
            let full = ContextPack {
                files: vec![ContextFile {
                    id: "file:0123456789ab".into(),
                    bytes: 10,
                    why: vec!["seed".into()],
                    matches: 0,
                    co_changes: 2,
                    untrusted: text.clone(),
                }],
                owners: vec![ContextOwners {
                    id: "owners:0123456789ab".into(),
                    bytes: 10,
                    carry: Some("identical".into()),
                    untrusted: text.clone(),
                }],
                history: vec![ContextChange {
                    id: "change:0123456789ab".into(),
                    bytes: 10,
                    changeset: id,
                    time: 1,
                    created_by: Some("ada".into()),
                    concurrent: 0,
                    untrusted: text.clone(),
                }],
                in_flight: vec![ContextWork {
                    id: "session:3".into(),
                    bytes: 10,
                    notice: Notice {
                        item: None,
                        level: "same_file".into(),
                        session: Some(3),
                        principal: Some("bo".into()),
                        changeset: None,
                        count: None,
                        by: None,
                        similarity: None,
                        via: None,
                        landed_on: None,
                        stacked: None,
                        untrusted: NoticeText::default(),
                    },
                }],
                ref_health: Some(ContextRefHealth {
                    id: "ref:0123456789ab".into(),
                    bytes: 10,
                    head: id,
                    green_ref: "green/main".into(),
                    green: None,
                    behind: None,
                    red: None,
                    required_checks: vec![],
                    suspects: vec![ContextSuspect {
                        changeset: id,
                        seq: 4,
                        actor: None,
                        time: 1,
                        created_by: None,
                        untrusted: text.clone(),
                    }],
                }),
                notes: vec![ContextNote {
                    id: "note:7".into(),
                    bytes: 10,
                    note: 7,
                    kind: "gotcha".into(),
                    trust: "human".into(),
                    endorsed_by: Some("hugo".into()),
                    stale: Some(false),
                    principal: "ada".into(),
                    created: 1,
                    more: true,
                    untrusted: ContextNoteText {
                        anchor: "src".into(),
                        title: "t".into(),
                        body: "b".into(),
                        paths: vec!["src/a.rs".into()],
                    },
                }],
                cut: vec![ContextCut {
                    section: "files".into(),
                    items: 1,
                    bytes: 9,
                }],
                omitted: vec![ContextOmitted {
                    section: "in_flight".into(),
                    reason: "timeout".into(),
                }],
                ..pack
            };
            let v = serde_json::to_value(&full).unwrap();
            assert_has(
                &v,
                &[
                    "ref",
                    "head",
                    "budget_bytes",
                    "bytes",
                    "files",
                    "owners",
                    "history",
                    "in_flight",
                    "ref_health",
                    "duplicates",
                    "notes",
                    "cut",
                    "omitted",
                ],
                "ContextPack",
            );
            assert_has(
                &v["notes"][0],
                &[
                    "id",
                    "bytes",
                    "note",
                    "kind",
                    "trust",
                    "endorsed_by",
                    "stale",
                    "principal",
                    "created",
                    "more",
                    "untrusted",
                ],
                "ContextNote",
            );
            assert_eq!(
                v["notes"][0]["untrusted"],
                json!({ "anchor": "src", "title": "t", "body": "b", "paths": ["src/a.rs"] })
            );
            assert_has(
                &v["files"][0],
                &["id", "bytes", "why", "co_changes", "untrusted"],
                "ContextFile",
            );
            assert!(v["files"][0].get("matches").is_none(), "zero omitted");
            assert_has(
                &v["owners"][0],
                &["id", "bytes", "carry", "untrusted"],
                "ContextOwners",
            );
            assert_has(
                &v["history"][0],
                &[
                    "id",
                    "bytes",
                    "changeset",
                    "time",
                    "created_by",
                    "untrusted",
                ],
                "ContextChange",
            );
            // A notice with an id and a size beside its own fields.
            assert_has(
                &v["in_flight"][0],
                &["id", "bytes", "level", "session", "principal", "untrusted"],
                "ContextWork",
            );
            assert_has(
                &v["ref_health"],
                &["id", "bytes", "head", "green_ref", "suspects"],
                "ContextRefHealth",
            );
            assert_has(
                &v["ref_health"]["suspects"][0],
                &["changeset", "seq", "time", "untrusted"],
                "ContextSuspect",
            );
            assert_eq!(v["files"][0]["untrusted"], json!({ "path": "src/a.rs" }));
            let back: ContextPack = serde_json::from_value(v).unwrap();
            assert_eq!(back, full);
        }
    }
}

#[cfg(test)]
mod git_style_shape {
    use super::*;

    /// `/v1/git/style` (ADR 0090): field names are part of `/v1`.
    #[test]
    fn git_style_json_shape() {
        let none = serde_json::to_value(GitStyleResponse { style: None }).unwrap();
        assert_eq!(none, serde_json::json!({"style": null}));
        let set: GitStyleRequest = serde_json::from_str(r#"{"style":"trailer"}"#).unwrap();
        assert_eq!(set.style, "trailer");
        let r: GitStyleResponse = serde_json::from_str(r#"{"style":"plain+provenance"}"#).unwrap();
        assert_eq!(r.style.as_deref(), Some("plain+provenance"));
    }
}
