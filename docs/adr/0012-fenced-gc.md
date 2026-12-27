# 0012. Fenced two-phase blob garbage collection
Status: Accepted; the mark of both phases is incremental, and collect reads
condemnation rows in batches, since ADR 0033. Amended 2026-10-22 (ADR 0059
section 11): `gc` refuses, rather than warns about, a `--fence` the request
and statement timeouts it is given do not cover, unless `--unsafe-fence`;
and condemn and collect hold the store-wide `gc` lease, so "no two GC runs
overlap" is enforced instead of assumed. Amended 2026-12-12: condemn
prunes expired `blob-claim-v1` rows (see "Pruning claims"). Amended
2026-12-17 (see "Deletes that outlive their run").
Date: 2026-10-15

## Context
ADR 0008 deletes a blob after checking, immediately before the delete, that no
claim is newer than the grace window. A claim, upload or changeset that lands
between that check and the delete loses the blob: the window is microseconds,
but nothing bounds it, and the loss is silent corruption (a stored changeset
pointing at a missing blob). Closing it needs the delete to be ordered against
every request that might rely on the blob, and neither filesystems nor object
stores offer a delete conditional on metadata.

## Decision
GC becomes condemn, fence, collect. The server refuses to rely on a condemned
blob, the fence outlasts every request that checked before the condemnation,
and the final delete is ordered against uploads by a two-flag handshake in
meta.

### State (derived data, all keyed by blob hash; no format change to existing data)
| Kind | Value | Written by |
|---|---|---|
| `blob-condemned-v1` | unix seconds, 8 bytes big-endian, from the GC host's clock | condemn |
| `blob-rescue-v1` | the condemnation time the writer observed, 8 bytes big-endian | uploads of a condemned blob; collect, for blobs a changeset references |
| `blob-doom-v1` | condemnation time (8 bytes big-endian), then one state byte: 0 deleting, 1 abandoned, 2 deleted | collect |
| `blob-doom-seen-v1` | the condemnation time a `deleted` doom answers, then when a collect first saw it (8 bytes big-endian each; added 2026-11-25, see "Pruning") | collect |
| `blob-claim-v1` | unchanged (ADR 0008); now also written by every upload; deleted by condemn once expired (2026-12-12, see "Pruning claims") | `missing_blobs`, `put_blob` |

A blob is **condemned** iff its condemnation time is strictly greater than its
rescue value (or it has no rescue row). A condemnation is **blocked** while it
is condemned, or while its doom row names the current condemnation time with
state *deleting*. Absent rows mean "not condemned". Rows cannot be deleted, so
they accumulate harmlessly (until the amendments under "Pruning" and
"Pruning claims" below, which delete only rows no reader needs any more): a re-condemnation is written strictly later than
the previous one (`max(now, previous + 1)`), which makes any older rescue
stale by construction.

The rescue value is the observed condemnation time, not the server's clock.
Using "a claim newer than the condemnation" as the rescue was rejected:
derived rows are last-writer-wins, so a slow request that read "not condemned"
could overwrite a rescue with an older claim time, silently re-condemning a
blob a client had just been told was safe. Rescue writers only write when they
saw a condemnation, and all of them write the same bytes. Server clocks play
no part in the fence.

### Phases
1. **Condemn** (`leep-server gc condemn`). Mark every stored changeset's
   reachable blobs, then for each unmarked blob older than
   `started_at - grace` with no claim at or after that cutoff, write
   `blob-condemned-v1` unless it is already condemned (its earlier time
   stands). Deletes nothing. `--dry-run` writes nothing.
2. **Fence.** Wait `--fence` (default 10m; 15m since 2026-10-21, below). `leep-server gc` sleeps; operators
   who prefer short processes run `gc condemn` and, later, `gc collect`.
3. **Collect** (`leep-server gc collect --fence 15m`). Record `started_at`,
   mark again, then for each blob with a condemnation row whose time is at
   most `started_at - fence` (younger rows are left for a later run):
   - not condemned any more (rescued): skip;
   - marked: write the rescue (so clients can reuse it) and skip;
   - store modification time newer than the condemnation: skip (a write that
     recorded no rescue);
   - otherwise: write doom *deleting*, **re-read** condemnation and rescue; if
     rescued, write doom *abandoned* and skip; else delete the blob and write
     doom *deleted*.

   A crash leaves rows that the next run resolves: condemned blobs stay
   condemned (reported missing, rescued by re-upload, re-condemned or
   collected later), and a *deleting* row left by a crashed collect is
   completed by the next collect.
4. `gc` refuses a zero fence unless `--unsafe-no-fence` (only valid with no
   server running). Phases are separate processes: collect derives "condemned
   by which run" from the stored times, so there is no run state.

### Server behavior
- `POST /v1/blobs/missing` reports a blocked blob as missing and does not claim
  it. Fence read first, then existence.
- `PUT /v1/blobs/{hash}` (`Repo::put_blob`) stores, writes a claim, and if the
  blob has a condemnation row writes the rescue and reads the doom row. On
  *deleting* it polls (up to 30s, then 409) until the state changes; on
  *deleted* it stores the bytes again, so the 204 means "present and safe".
- `POST /v1/changesets` (`Repo::create_changeset`): for each `Modify` content,
  a blocked blob is rejected exactly like a missing one (400 "missing blob");
  the client re-uploads and retries. The fence is read before the existence
  check.
- Tree nodes are written through the same rescuing write
  (`Repo::put_rescuing`), since a server-built tree node may equal a condemned
  orphan.
- Server-built changesets (`merge`, `rebase`, `land`) skip the condemned check
  because their blobs are (a) referenced by stored changesets, which every
  mark covers, or (b) the merge result blob, written with `put_blob`. The
  only server path that writes a new file blob is the merge in
  `leep-derive::merge`; `leep-git import` also uses `put_blob`. Nothing else
  calls `BlobStore::put` for blobs a changeset may reference.
- All of these read durable meta directly. `CachedBlobStore::contains` already
  bypasses the cache; derived rows are never cached.
- `--request-timeout` (env `LEEP_REQUEST_TIMEOUT`, default 5m, 0 disables)
  adds a tower-http `TimeoutLayer`: a request still running after the timeout
  is aborted with 408 and performs no further writes.

### Safety argument
Let a blob B be deleted by collect run C, condemned at time c, with C starting
(mark begins) at m >= c + fence. Suppose a stored changeset X references B
(directly, or through a tree). We show a contradiction in every case. X was
stored by `create_changeset`, `store_server_changeset` or an earlier
version, in a request R that relied on B.

Assume `fence > request timeout + clock skew + 1s`, `grace > request
timeout`, and no two GC runs overlap.

(a) X was stored before m. Then X is in the mark of C, B is marked, and C
skips it. Contradiction.

(b) R's last read of B's fence state preceded c (so R saw "not condemned").
R's changeset write happens within the request timeout of that read, so before
`c + timeout < c + fence <= m`. This is case (a). The same holds for tree
nodes and merge blobs, whose "read" is the rescuing write.

(c) R read B's fence state after c and X is stored at or after m. Then R saw B
unblocked: not condemned, so a rescue with value >= c exists, and no *deleting*
doom row for c. Collect's per-blob order is: write doom, then read the rescue.
The rescue was written by an upload U (or by collect itself, in which case
B was marked, case (a)). U's order is: write the rescue, then read doom. In
any total order of the four meta operations, either U's doom read follows
collect's doom write, or collect's rescue read follows U's rescue write
(otherwise each read would precede the other's write in a cycle). If collect's
rescue read follows U's write, collect sees the rescue and abandons: B is not
deleted. If U's doom read follows collect's doom write, U sees *deleting* and
waits; it returns only after collect finishes, then writes the bytes again if
the delete happened, so B exists when U returns. A request that relied on B
through U's rescue before that (the "missing then create across the boundary"
case) reads *deleting* as blocked, or reads *deleted/abandoned* after the
delete finished, and its existence check follows its fence read, so it sees the
bytes missing and rejects, or sees them restored. Either way B is not deleted
out from under a changeset that will be stored. Contradiction.

(d) R read the fence state after c, saw B blocked, and rejected. R stores
nothing.

`missing_blobs` then `create_changeset` across the condemnation boundary: a
"present" answer before c is a case (b) request (its create is checked again
and either passes before c, fenced, or sees the condemnation and fails). A
blob condemned between the two calls makes the create fail with "missing blob"
and the client re-uploads.

Multiple servers: every check reads shared meta; the request timeout applies
per server; the proof never used server-local state. The blob cache: a cached
blob can be served to readers after deletion, but only blobs no changeset
references are deleted, and `contains` (the only existence test used by
checks) asks the durable store.

Clock skew. The fence compares only GC-host timestamps: condemnation times
(GC clock) against `started_at` (GC clock), so skew between GC and servers does
not enter the comparison. Skew enters through the real-time bound in (b): the
request timeout is measured on the servers, the fence on the GC host, so run
with `fence >= timeout + skew + margin`; the default 10m against 5m leaves five
minutes. (Superseded for Postgres by "Statement bound" below: the fence must
also cover the statement timeout, and the default is 15m.) The store modification time check compares the blob store's clock with
the GC clock and is a second line of defence only: a skewed result keeps a
blob or defers to the rescue rows, and never deletes a blob a rescue protects.
Condemnation times never go backwards for one blob, even if the GC host's clock
steps back.

### What remains (not safety)
- Requests may take up to the timeout; a legitimate 512 MiB upload over a slow
  link can exceed 5m. Raise `--request-timeout` and `--fence` together.
- A statement already sent to Postgres when a request is aborted can still
  commit shortly afterwards. The fence margin absorbs this; do not run with
  zero margin.
- A server paused for longer than the request timeout (VM freeze) can resume a
  request after its deadline: the timeout bounds running time, not wall time
  across a suspend. Treat the margin as covering this, or restart servers
  after a long freeze.
- If GC is killed between "doom deleting" and the delete, uploads of that one
  blob answer 409 until `gc collect` runs again.
- Collect reads one meta row per blob (to find condemnations): O(blobs) point
  reads, in addition to the changeset scan.
- Pruning (amended 2026-11-25). The rows were never deleted, so every blob
  ever deleted kept at least a condemnation and a doom row for good, and
  segment churn (ADR 0103, 0104) made that steady. A collect now records,
  in a `blob-doom-seen-v1` row (the condemnation time the doom answers,
  then the collect's start time), when it first sees a blob's doom say
  `deleted` for the condemnation that stands; never in the run that
  deleted it, which also drops any seen row left from an earlier delete of
  the same blob (stored again without its condemnation answered, then
  collected for that same condemnation), so a sighting always starts at
  the latest delete. Once that is 30 days old, a collect deletes the condemnation,
  rescue, doom and doom-seen rows: the condemnation first, so a reader in
  between finds none, as it does after. The age counts from the delete, not
  the condemnation: a blob condemned long ago keeps its rows through the
  delete, so an upload whose write raced it still finds the condemnation
  and the `deleted` doom and writes the blob again. Collect holds the `gc`
  lease, so no condemn races it. An upload of the same bytes after the
  prune is simply new. A rescue row an upload writes during a prune, or
  for a blob that is never deleted again, stays: it is inert without its
  condemnation, but nothing prunes it (a known, small leak).
- Pruning claims (amended 2026-12-12). Every upload and every "present"
  answer writes a `blob-claim-v1` row, and nothing deleted them, so they
  grew with every blob ever stored or checked: about 6,000 rows, 0.9 MB on
  Postgres, on an aged store (ADR 0105's census). Condemn is the only pass
  whose decisions read them (`verify` checks their structure), and a
  claim keeps a blob only while it is at or after `started_at - grace`.
  Condemn now ends, after its listing and outside a dry run, by deleting
  every claim older than `started_at - grace - fence`: claims this run
  already ignored, with the fence as a margin for a later run whose clock
  reads earlier (a GC host's clock stepping back, or a second GC host).
  That margin is a choice, not something the safety argument above
  provides: the skew the fence covers there is between servers and the GC
  host, for the request bound; and `--unsafe-no-fence` leaves no margin
  at all. The delete is `delete_derived_values` with the value listed,
  one statement on the SQL stores, so a claim an upload or a dedup check
  rewrites between the listing and the delete has a newer time and stays;
  rewriting the same bytes would take a server clock more than a grace
  behind, whose claim had already expired. Rows that do not decode stay
  (`claimed_since` treats them as protecting; `verify` reports them).
  Condemn holds the `gc` lease and checks it before each delete; a crash
  or a lost lease part way leaves claims the next run prunes. Steady
  state is one claim per blob uploaded or checked within the last grace
  plus fence. No encoding or trait changes: the conditional delete
  already exists on every backend (`check_cas_derived_contract`). The
  report's `claims_pruned` counts them.

  Claims are outside the safety argument above, which rests on
  condemnations, rescues, the fence and the doom handshake: a changeset
  never references a condemned blob, so no pruned claim can lose a
  referenced one. A claim pruned too early costs a re-upload. A run with
  a shorter grace than the next prunes claims of blobs it keeps for
  other reasons (referenced, modified within its grace, unknown age, a
  possibly live derived segment, a live mark segment); if such a blob is
  an orphan with an old modification time by the next, longer-grace
  run, that run may condemn it although a client was told it exists
  within its grace. The client's commit then gets "missing blob", it
  uploads the blob again, and the upload rescues it.

## Consequences
- ADR 0008's residual race is closed under the stated assumptions; its other
  parts (mark, grace, listing traits) stand.
- A condemned blob that a client believed present costs the client one extra
  upload and retry, never a corrupt changeset.
- Uploads add one meta write (claim); uploads and tree-node writes add one
  meta read.
- A server built before this ADR does not read the new rows, so mixed fleets
  must be upgraded before the first condemn.
- Operators run `gc` from cron as before; the command now takes at least
  `--fence` to finish, or run `condemn` and `collect` as two scheduled jobs.

## Security review 2026-10
See [SECURITY-REVIEW.md](../SECURITY-REVIEW.md). No request can make GC
delete a reachable blob: claims only keep blobs, rescues are written only by
uploads of the exact bytes, condemned blobs are refused in changesets, and
derived indexes live in metadata, not the blob store. No client can block a
collect; an upload waits at most 30 s and then gets 409. Read tokens can
write claims through `POST /v1/blobs/missing` and so keep known orphans for
as long as they keep asking (S-11, accepted; see ADR 0007's note).

## Statement bound, 2026-10-21
"A statement already sent to Postgres when a request is aborted can still
commit shortly afterwards" understated it: sqlx sends no cancel request when a
query's future is dropped, and Postgres does not notice the client leaving, so
the statement ran to its end however long that took (a test in `leep-meta`,
`postgres_a_dropped_query_keeps_running_without_a_statement_timeout`, shows it).
The server now sets `statement_timeout` on its data pool to
`--meta-statement-timeout`, by default `--request-timeout` plus 5 s (the margin
lets the request's own 408 come first), so Postgres cancels such a statement.
Lease connections, migrations (`SET LOCAL statement_timeout = 0`) and the
command-line tools are not bounded.

For case (b) this turns an unbounded tail into a bound: a write sent before the
request's deadline commits at most `request timeout + statement timeout` after
the request's fence read. The invariant GC now relies on is therefore

    fence > request timeout + statement timeout + clock skew

with the statement term on Postgres only (on SQLite a write can outlast its
request too, but a collect cannot mark while one does, except a lone statement,
which stores no changeset: see "SQLite writes that outlast their request"
below). With the defaults that is 5m + 5m 5s + skew, so the
default `--fence` is now **15m** (it was 10m, which held only for statements
that finish within the request). `gc` evaluates the invariant with the
`--request-timeout` and `--meta-statement-timeout` it is given (the flags are
global, and their `LEEP_` variables apply, so run it with the servers'
environment), allowing one minute of skew, and logs a WARN naming the numbers
when `--fence` does not exceed them, or when either bound is off, since then no
fence is safe. It warns rather than refuses because those are the servers'
settings, which `gc` can only be told. Deployments that want a shorter fence can
set a short `--meta-statement-timeout` instead (a request's statements take
milliseconds; `30s` gives `fence > 5m 30s + skew`). `repack --fence` keeps its
10m default: it guards reads of loose copies, which statements do not make.

## Deletes that outlive their run, 2026-12-17

The argument above assumes that no two runs overlap. The lease enforced that
only between steps: a run checked it, then called the store. A delete that
stalled in that call past the 60 s TTL (an object store client retries for
three minutes) was applied after the next run had settled the announcement,
and so after an upload waiting on it had been answered: the blob was lost. The
changeset sweep had the same gap around `delete_changesets`. Found in review;
tests: `a_delete_held_past_the_lease_spares_a_later_upload`,
`a_changeset_delete_held_past_the_lease_spares_a_later_child`.

Two rules close it, for blobs and changesets:

1. **A run sends nothing once its lease is in doubt.** The whole of condemn and
   collect runs under the lease (`gc_lease::while_held`): it is checked each
   time the run would go on, and the run is dropped, inside a store call if it
   is in one, 50 s after its last successful renewal was sent. The store
   client's timeouts and retries therefore do not enter the argument.
2. **The next run waits a fence before it settles what it finds announced.** A
   *deleting* row found by a collect belongs to a run that stopped, since the
   lease is exclusive. That run sent its last request before this one took the
   lease, so it has had a whole fence by the end of the wait (`Leftovers`).
   That is an allowance, not a bound: the fence comes from the servers'
   request and statement timeouts, which do not limit gc's own calls to a disk
   or a bucket. Only then does collect delete, abandon or finish. It settles a rescued blob as
   *deleted*, not *abandoned*: the late delete may have followed the waiting
   upload's bytes, and *deleted* makes that upload write them again. It does not
   prune the rows of a blob it settled, which that upload is about to read.
   Condemn does not condemn again what was rescued from such a delete, which
   would end the writer's wait early. If nothing references that blob after
   all, it is garbage for one more condemn and collect than before.

Dropping the run is not the same as stopping its last step. What can still be
applied after the drop, and only the wait covers:

- *Filesystem.* Each step (hide the packed copies, unlink the loose one, look
  again) is one task on tokio's blocking pool. A started one runs to its end;
  one still queued runs too unless the process exits first, which a gc's does
  once its started tasks have ended. A collect deletes one blob at a time, so
  its pool does not fill up. A disk call that hangs is the case that can take
  long.
- *Object store.* The retries belong to the dropped call, so there are none
  after it. One request may be with the bucket already.
- *Postgres.* A transaction without its `COMMIT` sent rolls back. A single
  statement already running finishes.

A delete dropped between two of its steps leaves the blob announced, and
whole, partly hidden or gone. The next collect deletes it again or, if it was
rescued, settles it; both work from any of these states.

Nobody can call back a request already sent, so a margin in the lease alone
would not do: it would have to exceed the longest a bucket or a disk can take.
The wait costs a run one fence, only after a run died or stalled inside a
delete. Clocks of two hosts are never compared: the TTL is judged by the
store's clock, and the 50 s and the wait by each run's own monotonic clock.
What stays exposed is in OPERATIONS.md, under "Choosing durations".

**Blobs already gone.** Only listed blobs were revisited, so the announcement
of a blob that a dead collect had deleted stood until an upload of it had been
refused, leaving a copy that a later collect listed. Collect now ends with a
pass over the *deleting* rows its listing left, after the same wait:

- The blob is gone: settled as *deleted*. Test:
  `the_next_collect_settles_deletes_of_blobs_already_gone`.
- The blob is stored and rescued, by an upload that came after the listing:
  settled as *deleted*, as above. Test:
  `an_upload_during_the_wait_is_answered_and_kept`.
- The blob is stored and still condemned: left for the next collect's listing,
  which deletes it. Test:
  `an_announced_blob_still_stored_is_left_to_the_listing`.
- The row answers an older condemnation than the one that stands: ignored,
  with no wait, since it refuses nobody. Test:
  `an_announcement_for_an_older_condemnation_costs_no_wait`.

The report counts the settled ones as "deletes an earlier run left unsettled".
Their rows, too, are kept from that run's prune:
`a_settled_delete_of_a_gone_blob_keeps_its_rows`. The pass lists the doom rows
itself, so a collect now lists them twice: here and in `prune_fence_rows`.

## SQLite writes that outlast their request, 2026-12-27
The statement bound above took SQLite statements to end with their request.
They do not quite: a statement handed to its connection's thread runs on when
the request ends, and since ADR 0151 a create's rows are written by a commit
that several requests share, which runs apart from them all. The invariant
needs no term for this, for three reasons.

- A shared commit leaves out the writes whose requests have ended, once it has
  the write lock, on every try. So a write that waits, for a turn, a
  connection or the lock, however long, is not made after its request ended.
- A transaction may already have had the lock when its request ended. A
  collect takes its lease (above) before it reads the clock and marks, and the
  lease is a row of the same database. If the transaction had the lock first,
  the lease is written, and the mark begins, only after it ended: the mark
  reads its rows, and no blob they name is deleted. If the lease came first,
  the transaction began within the request timeout of the request's fence
  read, so that read came less than a request timeout before the collect
  started. What the collect may delete was condemned a whole fence before
  that, so the request saw it and was refused.
- A lone statement, which commits by itself (`cas_derived` is one), may still
  wait for SQLite's lock when its request ends, and is made if it gets the
  lock. SQLite gives up after 30 s, so it writes at most about that long after
  its request ended. `gc` wants a fence longer than the request timeout by its
  one minute for clock skew, which covers the wait and leaves the clocks half
  of it. No lone statement stores a changeset.
