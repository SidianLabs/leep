# 0153. What a target holds of many refs, in one request
Status: Accepted
Date: 2026-12-27

## Context
A team running many agents ends up with hundreds of review refs, and
`leep branch` lists names only. Whether one of them landed, and may be
deleted, takes `leep branch -d NAME` one ref at a time, and that refuses
rather than explains. The same answer from the endpoints that exist costs
three to five requests per ref (merge base with squashes, the head's recent
log, landed copies, the ref log, review requests): about 1,000 requests for
200 refs, each against the read classes. Landed copies also need a write
token, so a read token could not say that a ref landed as a rebased copy.

A ref whose work reached the target by a hand-made change or a merge
resolution carries no squash row and no copy row, so the server cannot
prove that it landed. It can still say whether the target's head has the
ref's content at every path the ref changed.

## Decision
- **`POST /v1/ref-status`** takes `{target, refs}`, at most 256 refs, and
  answers one entry per ref, in order: how the target holds it, the file
  comparison where nothing holds it, the newest review request of one of
  its own commits, and its last move from the ref log. It reads only and is
  never cached. It is not under `/v1/refs/`, where `POST /v1/refs/status`
  is the compare-and-swap of a ref named `status`. Advertised as
  `ref-status`.
- **Held states**, judged with the rules `leep branch -d` uses (the squash
  judgement moved to `leep_core::squash_hold`, which both the CLI and the
  server call):
  - `ancestor`: the tip is in the target's history (the target itself
    too). It stays `ancestor` when a revert of the tip stands since, with
    `revert` and `why` set. Only a revert of the tip itself is looked
    for: a revert of an earlier commit of the ref is not noticed. Its
    `ahead` is 0, as the tip is its own fork;
  - `squash`: a squash in the target holds the tip and no revert since
    that is marked with `leep.revert_of` undoes it. An undo made by hand is
    not seen, as for `branch -d`;
  - `copies`: the target holds the server's rebased copy of the tip, and
    no revert since undoes it (a copy is judged for reverts as a squash
    is);
  - `earlier`: a squash holds the ref only up to an earlier commit;
  - `reverted`: a squash held it and a revert since undid it;
  - `not_known`: nothing shows that it landed, with `why` where there is
    more to say: no such ref, no common history, a squash reverted and put
    back, a squash too old to scan for reverts, squashes not counted (the
    index of them is not complete, or could not be read), copies not
    looked up, or a read that failed;
  - `not_checked`: not reached within the time limit.
  A ref that cannot be read answers `not_known` with why; the other refs
  still answer. Only a missing target (404) or too many refs (400) fail the
  request.
- **Own commits.** A ref's own commits are those on its first-parent line
  above the fork's generation, at most 100 (`ahead`); commits a merge of
  the target brought in sit on second parents and are not its own. The
  review request is the newest, among the newest 1,000 requests, whose
  changeset is one of them. Its state is as stored, so a request whose
  change has just landed can still read as open. The requests are read
  once, under the time limit, and not at all for no refs; when the read
  fails or is cut, `requests_read` is false and no ref names a request.
  A failed read leaves `complete` true; a cut one makes it false.
- **Copy rows are read once.** Every ref's look for a landed copy scans the
  target's line; the rows read are kept for the whole request, as a batch
  land keeps them, so 256 refs do not read the line 256 times.
- **Two passes.** The first pass does the cheap checks for every ref. The
  file comparison, two tree diffs per ref, runs only in a second pass and
  only for refs nothing holds (`not_known` with a fork), so a short time
  limit costs comparisons before it costs states. It reads at most 1,000
  changed paths per ref; past that it says so. It is on by default, with no
  request field.
- **Time limit**: half the request timeout, at most 5 s. Refs not reached
  answer `not_checked`, comparisons not made say so in `why`, and
  `complete` is false. Each entry the limit cut (`not_checked`, or its
  files not compared) has `cut: true`, left out when false, so a client
  can ask again for exactly those; `complete` false with no entry cut
  means the review requests were cut. Nothing is guessed under the limit.
  `complete` says only that nothing was cut by time: a comparison skipped
  for too many paths says so in its ref's `why`, and a failed read of the
  requests only makes `requests_read` false. A client reads both: where
  entries were cut too, it cannot tell a cut read of the requests from a
  failed one.
- **`revert` over `state`.** A state with `revert` set was undone since;
  an `ancestor` stays `ancestor` then, so a client that reads `state`
  alone would take it for landed.
- **Errors stay in the log.** A read that fails for one ref answers
  `not_known` with a fixed text; the error itself, which may name a
  database or a path, goes to the server log with the ref's name.
- **Who may ask.** A read token may call it: it is a query, like
  `POST /v1/context`. This adds the path to the auth layer's list of POST
  queries. Landed copies are looked up only for a caller who may call
  `POST /v1/landed-copies` (a write token, or a server without auth);
  `copies_looked_up` says which, and for a read token the refs that would
  need it say "copies not looked up: needs write access".
- **Read class** `ref_status`, with its own permits (default half the
  cores, at least one), refused with 503 when full like the other classes.

## Consequences
- `leep branch --status` lists 256 refs per round trip instead of about
  five requests per ref. Against a server without the feature it says the
  server is too old and names `leep branch -d NAME`; it does not fall back
  to the old endpoints.
- Equal content is printed beside "not known to be landed", never instead
  of it: someone may have made the same change.
- The answer never says a ref may be deleted; `leep branch -d` checks again.
- Open for the owner: whether a read token should learn landed copies here.
  The work per ref is bounded (one lookup of the tip), but it widens who
  may learn what `/v1/landed-copies` keeps to write tokens.
