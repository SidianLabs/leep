# 0060. Protect lands from expensive reads, and admit lands per ref
Status: Accepted (section 1, `search` and `land_check` classes, section 2 and section 3; see "Implementation notes"); the `diff_large` class proposed. Amended 2026-10-23: `--land-queue-batches` defaults to 4 after E5c (section 2, "Default after E5c"). Amended by ADR 0068: the default bound is `--land-queue-seconds 5s`; `--land-queue-batches` replaces it when given. Amended by ADR 0074: the `blame` and `log_filtered` classes are built and on by default. Amended 2026-12-24 and 2026-12-25: section 3 is built and served ("Implementation notes", "Section 3"). Amended 2026-12-29: a search without `Leep-Indexing` waits for the indexer without its permit (last section).
Date: 2026-10-21

## Context
Lands and reads share one server's cores. On small hosts the expensive
reads win, and lands queue behind them until clients time out and resend.
Three experiments on the two-core VPS and the Linux store measured this.
`docs/PERFORMANCE.md`, under "On all of Linux (VPS)", has the full numbers:

- **"Land leader on its own runtime (E1)".** Without reads, one ref lands
  61 to 77 times a second at 64 agents. In the swarm with the default read
  mix it lands 1.6 to 3.8 times a second, with a land p50 of a minute or more.
  Leaving search out of the mix raises lands/s about ten times (30.4 and
  18.8 at 500 and 2,000 agents). Running the land leader on a tokio runtime
  of its own changed nothing: the limit is cores, not scheduling.
- **"Indexing split on one host (E1b)".** No query derived anything inline,
  locally or split, because Linux's search index was already warm. The cost
  is executing the search, about 20 to 30 s of CPU per search over ~90k
  files. Moving indexing to another process (ADR 0058) cannot give those
  cores back on one host, and did not.
- **"Conflicts per land (E3)".** With realistic stale bases and hot files,
  each change takes 2.4 to 6.4 extra sends (re-lands after conflicts plus
  resends after timeouts) at 500 to 2,000 agents. At 5,000 agents a change
  takes about 3.5 minutes to land, with 5.8 to 7.9 sends per change. In the
  window the box landed about 0 a second. Nothing landed twice or was lost,
  but most of the work was resends.

Two things are missing. Nothing bounds how many expensive reads run at once.
ADR 0020's limits are per token, and a fleet of agents each running one
search is within every token's limit. And nothing bounds a ref's land
queue. A land waits in an unbounded queue past the client's 30 s timeout,
and the client then sends it again into the same queue. ADR 0056 dropped
the per-ref queue bound of its first draft from that change. This ADR
brings it back, measured in batches.

## Decision

### 1. Concurrency limits per class of expensive read
Each class of expensive read gets a semaphore of its own, taken with
`try_acquire` in the limits middleware after the per-principal limits of
ADR 0020. A request that finds its class full is refused at once, never
queued, for the reason ADR 0020 gives: a queue only moves the pile-up into
server memory. It gets `503`, code `unavailable` (FORMATS.md, "Error
codes"), with `Retry-After` and `Leep-Refused: read-class` (section 2,
"Answer", says why the header). The permit rides in the response body like
ADR 0020's concurrency guard, so it is released when the body ends or the
request is dropped.

| Class | Requests | Default permits |
|---|---|---|
| `search` | `GET /v1/search/{rev}` | max(1, cores / 2) |
| `land_check` | `POST /v1/land/check` (section 3) | max(1, cores / 2) |
| `blame` | `GET /v1/blame/{id}` | off |
| `log_filtered` | `GET /v1/log/{id}` with a path, `author` or `extra` filter | off |
| `diff_large` | `GET /v1/diff` whose two sides are more than 1,024 generations apart | off |

- **Cores** is `std::thread::available_parallelism()`, which the server
  already uses for derivation and blame. On the two-core VPS search gets
  one permit, so at most one core searches and the other serves lands and
  cheap reads. ADR 0020 fixed its byte budget instead of deriving it from
  the host's memory, because memory needs cgroup parsing to be right in
  containers. Searches are CPU-bound, the permit count bounds cores, and
  `available_parallelism` already reads the CPU quota on Linux. The flag
  overrides it.
- **Classifying `diff`.** A diff's cost is known only once it runs. The
  generation distance of its two sides is a cheap proxy that is known
  before any work, because the handler reads both generations anyway. The
  threshold is a flag, and the swarm rerun (Testing) will check the
  proxy.
- **Never limited by this:** `POST /v1/land`, ref reads (`/v1/refs`,
  `/v1/resolve`, `/v1/reflog`), trees, files, blobs, changeset creates,
  `/v1/health` and `/v1/ready`. Their cost is small and bounded, and
  starving them is what this ADR prevents.
- **`Retry-After`** is the class's recent median request time divided by
  its permits, rounded up, between 1 and 10 s. A client that waits that
  long finds a permit about as often as one frees. The 10 s ceiling is the
  CLI's `MAX_RETRY_WAIT`: `leep` reports a longer wait instead of sleeping,
  so a higher clamp would fail `leep search` on every shed. Both bounds are
  starting values that the Testing runs will set.
- **Configuration.** `--read-concurrency CLASS=N|off`, repeatable
  (`LEEP_READ_CONCURRENCY`, comma-separated), and
  `--diff-large-generations` (1,024). It applies to every token, including
  `"unlimited"` ones. The class protects the server, not the token's
  share, so a token's own limits cannot opt out of it. The values are
  flags, so changing them needs a restart, like ADR 0020's server-wide
  defaults.
- **Metrics:** `leep_read_class_permits{class}`,
  `leep_read_class_in_flight{class}` and `leep_read_class_shed_total{class}`.
  Refusals also count in `leep_http_requests_total` as 503.
  `LeepServerErrors` subtracts `leep_read_class_shed_total`, as it does
  indexing answers, because a shed read is not a failure.
- **Alert:** `LeepReadsShedding`, a ticket, when a class sheds more than
  half its requests for 15 minutes (starting values). Expensive reads are
  then wanted faster than the host can serve them: add hosts (ADR 0058's
  split) or raise the class. It has a runbook in `docs/RUNBOOKS.md` when
  this is built.
- **Clients.** `leep` retries a `GET`, or a `POST /v1/land/check`,
  answered `503` `unavailable` with `Leep-Refused`, the way it already
  retries a 429 on a `GET`: at most four tries (`MAX_ATTEMPTS`), and it
  reports a `Retry-After` over `MAX_RETRY_WAIT` instead of waiting. It adds
  up to 50% random jitter to each wait, so shed clients do not return
  together. A dry run is safe to resend because it moves and records
  nothing (section 3); today's client resends only `GET`s, so the route is
  named explicitly. The MCP server returns the refusal to the agent as a
  retryable tool error that carries `retry_after`, and never sleeps inside
  the tool call. `leep-swarm` counts shed reads apart from timeouts.
- **Fairness.** `try_acquire` is not fair: a client that retries can lose
  each time to requests that arrive just as a permit frees. Jitter spreads
  the retries but does not prevent this. Starvation of a single search is
  an accepted risk; the client gives up after its tries and reports the
  refusal, and the shed metric shows the pressure.

### 2. Land admission per ref
The server that batches a ref's lands bounds that ref's queue. This is the
holder of the ref's lease under `--land-coordination on`, or the only
server otherwise. The bound is measured in batches, not lands:

- **Bound.** `--land-queue-batches N` (default `off`; 4 since 2026-10-23,
  see "Default after E5c" under "Implementation notes"). A land is refused
  when the queue already holds `N` batches: the waiting lands, divided by
  the 64-land batch limit and rounded up, plus one for a batch being
  replayed. A land waits about one batch time per batch ahead of it, so a
  bound in batches is a bound in time, whatever the batch sizes. A bound in
  lands would mean 64 times more waiting at full batches than at single
  ones. As a starting point, `N` times a full batch's time should be under
  half the clients' request timeout. The swarm runs in Testing set the
  default.
- **Where.** The check runs in `land_enqueue`, after the name checks and
  before `get_changeset`. It is one look at the in-memory `RefQueue` under
  the lock that enqueueing already takes. A refused unkeyed land costs no
  store read, no batch slot, and no lease work. A keyed land that finds the
  queue full first reads its id with one `find_lands`, outside the lock,
  the point read `answer_from_record` already makes for a collected
  original. If the id is recorded, the land gets the recorded answer, or
  400 `land_id_reused` for another changeset, instead of a 503. Without
  that read, a client whose first send landed but lost its answer would be
  refused on every resend while the queue stays full and spend its budget
  on a land that is done. The read is one indexed lookup by key, far
  cheaper than the changeset read and replay the refusal saves, and it
  happens only when refusing.
- **Queued lands.** Lands already queued are never dropped to make room.
  That holds per leader. When a leader loses its lease, its queued lands
  are rerouted (ADR 0056) and go through the new leader's admission like
  new arrivals, so they can be refused there.
- **Answer.** `503`, code `unavailable`, with `Retry-After` and
  `Leep-Refused: admission`. `Retry-After` is the number of batches ahead
  times the ref's recent batch time (a moving average), rounded up, between
  1 and 30 s (starting values). The header, not the status, carries the
  guarantee that the land was not admitted and nothing was done: a proxy or
  balancer can answer 503 on its own, before or after the land reached a
  server. Like `Leep-Land-Not-Leader` (ADR 0056), only a Leep server sets
  it, and only on a refusal made before any work. The body budget's 503
  refuses before the handler too, so it gets `Leep-Refused: body-budget`.
  A 503 `unavailable` without the header promises nothing.
- **Forwarded lands (ADR 0056).** A forwarded land counts against the
  leader's bound like a land that arrived there directly. The leader
  answers the refusal, and the follower relays it unchanged, `Retry-After`
  and `Leep-Refused` included, as an answered forward
  (`leep_land_forwarded_total{outcome=answered}`). The relay copies only
  `Content-Type` and `Retry-After` today, so `Leep-Refused` joins that
  list; without it the client could not resend an unkeyed land. The
  follower never
  batches it locally (H1), and does not route it again or count it as a
  failed forward. A follower has no queue for a ref it does not lead, so
  only the leader can judge the bound.
- **Clients.** A 503 `unavailable` with `Leep-Refused` from `/v1/land`
  means "not admitted". `leep land` waits the `Retry-After` plus up to 50%
  random jitter, so refused agents do not return together, and sends the
  land again under the same land id. The resend is safe twice over.
  Nothing was queued, and if an earlier send of the same id did land, the
  record answers it (ADR 0057). Because the header guarantees that nothing
  happened, `leep land` also resends an unkeyed land after this answer,
  and only after it: a 503 without the header is a 5xx, and an unkeyed
  land is never resent after a 5xx or a timeout. Resends after admission
  refusals have their own budget (five, or 60 s of waiting; starting
  values) beside the `LAND_RESENDS` for timeouts and 5xx. The MCP server
  follows section 1: it returns the refusal as a retryable tool error with
  `retry_after` and does not sleep inside the tool call. The agent resends
  under the same land id.
- **Metrics** (no ref label, as in ADR 0056):
  `leep_land_admission_refused_total{route=direct|forwarded}` and
  `leep_land_queue_batches`, the largest queue in batches over the refs
  this server leads. `LeepServerErrors` must not count these refusals
  either, including the follower's relayed copy, which its
  `leep_http_requests_total` also records as a 503.
- **Alert:** `LeepLandAdmissionRefusing`, a ticket, when more than 10% of
  lands are refused for 15 minutes (starting values; since E5c it also
  needs admitted lands to average past half the agents' land timeout, see
  "Default after E5c"). The ref is offered
  more lands than it can replay, which needs ADR 0056's next steps
  (pipelined or parallel replay), not a larger queue. It has a runbook
  when this is built.

### 3. A land dry run: `POST /v1/land/check`
Agents with stale bases mostly ask "does this still land?". Today the only
way to ask is to land, which takes a batch slot on the hot ref. A dry run
answers that question without the queue:

- **Route.** `POST /v1/land/check` takes the `LandRequest` body and
  answers with the `LandResponse` shape. It is a new route, not a
  `dry_run` field on `POST /v1/land`, because older servers drop unknown
  fields (ADR 0057, "Upgrade and mixed versions"). A dry run sent to a
  server from before this ADR would land for real. A new route gets `404`
  there, which is safe. A separate route also keeps ADR 0056's forwarding
  simple. Followers forward `/v1/land` bodies byte for byte without
  parsing them, and a flag in the body would send dry runs to the leader.
  `GET /v1/ready` lists the `land-check` feature, and clients use the
  route only when a server lists it. Adding a route is allowed for `/v1`.
- **What it runs.** It runs the same code as one land's `land_step`: the
  name, tag and `create` checks, the land-id record (`find_lands`), the
  ancestor and fast-forward tests, the landed-copy scan, the land policy,
  and the stack replay onto the head the server reads with `get_ref`. The
  replay goes into a `Staging` layer (ADR 0043) that is never flushed and
  is dropped with the request. So it writes no changeset, blob, ref,
  ref-log entry or land record. It writes derived rows only as any read
  may, for example under `--indexing local`, and `enforce_land_policy` may
  also call the review service. It never enters a `RefQueue` or takes a
  batch slot. It never takes, holds or asks for the land lease, and it is
  never forwarded. It runs on whichever server receives it, which spreads
  dry runs over every server instead of the leader. It rescues nothing
  from changeset GC (ADR 0059), because it makes nothing reachable.
- **Answer.** `Conflicts { onto, conflicts, clean }` is exactly what a land
  on that head would answer. `Landed { landed, rebased, attempts: 0 }`
  means it would land. `landed` is the copy the replay computed: it is not
  stored, and the real land usually makes a different copy because the
  head moves. `attempts: 0` marks a dry run. A land policy refusal is the
  same 400 (`needs_review`, `not_signed`, ...) that the land would get.
  When `find_lands` already holds the land id, the dry run answers the
  recorded result, as a resend of the land does (`recorded_step`):
  `Landed` with the recorded copy and `attempts: 0`, or 400
  `land_id_reused` if the id landed another changeset. The answer holds
  for the head it read. A land sent afterwards can still
  conflict.
- **Authorization and limits.** It needs a write token, like `land`, and
  charges the write bucket. It is the `land_check` class of section 1, so
  a burst of dry runs is refused with 503 before it can take the cores the
  leader needs.

### 4. Not adopted
- **The land leader on its own runtime.** E1 measured it with and without
  reads, at 500 and 2,000 agents and on the bench, and found no gain. On a
  host short of cores, a second runtime adds threads, not CPU.
- **Commutative lands batched into one changeset.** Folding a batch of
  non-overlapping lands into one changeset would cut replays and ref log
  rows, but it breaks what each land promises. A land id is recorded with
  the move that lands it (ADR 0057). Each land gets its own answer and its
  own ref log entry, with its own actor. Each rebased copy is linked to
  its original by `rebased-origin-v1`, with its signatures and reviews.
  One changeset for many lands would have one move, one id slot and one
  author.

## Consequences
- Under read load, lands and cheap reads keep cores. Expensive reads are
  refused when their class is full, so on small hosts searches are slower
  to get, with retries, and lands are faster.
- Clients see 503 `unavailable` on search, and on lands when an operator
  turns admission on. New `leep` and MCP versions wait and retry. Older
  ones report the 503 as an error, whose message says to retry.
- A land's longest wait in the queue is bounded by the admission bound
  instead of growing until clients time out and resend into the same
  queue.
- `/v1` gains one route, one feature string and one response header,
  `Leep-Refused` (`read-class`, `admission`, `body-budget`). No field,
  endpoint or code is added, removed or renamed. No persisted format,
  schema or hash changes, and there is no migration.
- FORMATS.md gains the `Leep-Refused` header, and the `unavailable` row
  says that with the header the request was refused before any work and
  may be sent again, an unkeyed land included; without it, nothing is
  promised. Clients older than the header never resend an unkeyed land
  after a 503, which stays safe.
- New flags (`--read-concurrency`, `--diff-large-generations`,
  `--land-queue-batches`), five metrics and two alerts with runbooks.
- Limits are per server process. N servers run up to N times a class's
  permits, which is what is wanted when each server has its own cores.

## Alternatives considered
| Option | Why not, or not alone |
|---|---|
| Read replicas, or separate hosts for queries and indexing (ADR 0058's split) | The right answer on several hosts, where it adds cores. E1b showed it gives nothing on one host. It complements limits and does not replace them: a fleet can still saturate a query host |
| Cheaper search | A follow-up. 20 to 30 s per search over ~90k files with a warm index (E1b) needs a profile of its own (trigram filter selectivity, blob reads per candidate). Limits are still needed whatever a search costs |
| An expensive-read class per token (ADR 0020, "Alternatives") | Bounds one token, not the server. Thousands of agents each running one search stay within their limits |
| Queueing expensive reads instead of refusing | Holds connections and memory, and hides overload from clients. ADR 0020 chose refusing for the same reason |
| Bounding the land queue in lands | A wait depends on batches ahead, not lands. A lands bound is 64 times looser at full batches than at single ones |
| A `dry_run` field on `POST /v1/land` | Older servers drop the field and land for real, and followers would have to parse bodies they forward byte for byte |
| A lower OS or tokio priority for reads | E1: isolating the leader's scheduling did not help when cores are the limit |

## Not changed
- Refs move only through `cas_ref` and its logged variants. Admission and
  the dry run never move a ref, and the dry run never writes a changeset,
  blob, ref-log entry or land record.
- One ref log entry per land that moves the ref, with its actor, written
  in the same transaction as the move (ADR 0032).
- Conflicts are answered, never resolved by the server. The dry run
  reports them exactly as a land would.
- Land ids are recorded with the move, in the same transaction, and
  answered at any age (ADR 0057). A refused land records nothing, and the
  id stays free for the resend.
- ADR 0056's routing, lease and H1 rule are unchanged. A refusal is an
  answer, not a failed forward.

## Testing
- **Fault sweeps.** `LEEP_FAULT_SEEDS=300 cargo test -p leep-derive
  fault_tests`, with these new cases under store faults, each ending with
  the sweep's checks (nothing lost, nothing twice, the ref log replays):
  - `admission_refused_lands_nothing`: lands refused at a full queue, then
    resent under their ids, interleaved with batches that lose CAS races
    and fail commits;
  - `forwarded_land_refused_by_full_leader`: the follower relays the 503
    with `Leep-Refused` and `Retry-After`, never batches locally and
    never counts a failed forward;
  - `leader_killed_with_full_queue`: the leader killed or paused with its
    queue at the bound; every agent lands within TTL + 2 s of the takeover;
  - `land_check_writes_nothing`: dry runs racing lands under a wrapper
    store that counts writes of changesets, blobs, refs, ref-log entries
    and land records. No dry run writes any of them, and the ref log
    equals a run without them. Derived rows are not counted;
  - `admission_answers_recorded_land`: a keyed land refused at a full
    queue whose first send landed gets the recorded answer, not a 503;
  - `land_check_matches_land`: on a fixed head, a dry run's answer equals
    what `land_unstaged` answers (the same conflicts and `clean`; `Landed`
    where the land moves).
- **Read classes.** With a gated search on memory stores: a full class
  refuses at once with 503, `Retry-After` and `Leep-Refused: read-class`,
  `leep search` retries it within `MAX_RETRY_WAIT`, the permit is released
  when a request is cancelled or times out, and lands, ref reads and file
  reads go through while every search permit is held.
- **Crash test.** `cargo test -p leep-e2e --test crash` with
  `--land-queue-batches` set low enough that agents are refused. Agents
  resend after 503s, the server is SIGKILLed with a full queue, and the
  exactness checks (every commit once, one ref move per land) hold.
- **Swarm.** E1's reads arm again, on the same VPS and store, at 500 and
  2,000 agents, three rounds, shared runtime, with the search class at its
  default (one permit on two cores). It succeeds if lands/s recovers at
  least half of the gap to E1's no-search arm (30.4 and 18.8 lands/s) and
  no land is double or lost. It reports searches shed and admitted, and
  the admitted searches' p50. Then E3 with `--land-queue-batches` at a few
  values, to choose the default and to show whether sends per change fall.
  Each run also reports blame, filtered log and large diff times, to
  decide whether those classes need defaults, and the
  `leep_land_lock_wait_seconds` histogram, to show how many sends time out
  queued. These runs set the starting values above: permits, `Retry-After`
  clamps, resend budgets and alert thresholds.

## Rollout
- **Search and `land_check` limits are on by default.** A refused search
  costs one client a retry. An unlimited one costs every land on the host
  (E1: about ten times the lands/s), and that is today's default, not an
  edge case. The limit is a read limit, so correctness cannot depend on it.
  The `unavailable` code already tells clients to back off and retry.
  Permit counts are starting values that the swarm rerun will set. On
  large hosts, half the cores rarely binds unless searches are already
  crowding out everything else. `land_check` is a new route with no
  existing clients to surprise.
- **`blame`, `log_filtered` and `diff_large` ship off.** No measurement yet
  shows them starving lands. E1's no-search arm, which still ran them,
  landed 16 to 31 times a second against a 61 to 77 ceiling, so they are
  the next suspects. The swarm rerun decides their defaults.
- **The land queue bound ships off** until a swarm run with it on shows no
  resend storm. (E5c was that run; the default is 4 since 2026-10-23, see
  "Default after E5c".) That run needs the 503s answered with jittered waits,
  sends per change no higher than without the bound, and no double or
  lost lands. This is the rule ADR 0056 used for `--land-coordination`.
  Clients that honour the 503 ship first. Operators then turn the bound on
  per deployment.
- **Balancers.** A balancer that counts 503s against a backend's health
  would pull a shedding server out of rotation and push its load onto the
  others, which then shed too. `Leep-Refused` lets it tell these refusals
  from failures. OPERATIONS.md's balancer rule for `Leep-Indexing` gains
  `Leep-Refused`: a balancer must not count a 503 carrying either header
  against a backend. This ships with the limits, since search shedding is
  on by default.
- To back out, set `--read-concurrency search=off` or
  `--land-queue-batches off` and restart. Nothing persisted depends on
  either.

## Implementation notes
Section 1 is built for the `search` class (and, with section 3, the
`land_check` class), and sections 2 and 3 are built. The other classes
are not, and stay proposed (`blame` and `log_filtered` came with ADR
0074). What is built
differs from the text above as follows, each for the reason given.

### Section 1

- **`blame` and `log_filtered`** were built later, on by default, by ADR
  0074, which also puts `GET /v1/last-change` in `log_filtered`. The rest
  of this note now holds for `land_check` and `diff_large` only.
- **Classes not built.** `--read-concurrency` parses every class named in
  section 1, so the flag has its final shape. `land_check`, `blame`,
  `log_filtered` and `diff_large` accept only `off`, which is what the
  server does for them; a number for one of them stops startup with a
  message saying the class is not limited yet. Ignoring it would let an
  operator believe a limit is in force. `--diff-large-generations` does not
  exist yet.
- **Search pool permits (an addition).** Measurement after this ADR was
  written (`docs/research/search-cost.md`) found that searches also starve
  the metadata pool: a ref read went from 0.44 ms to 141 ms beside 64
  searches, and every land needs that pool. Bounding concurrent searches
  bounds this too, but on a large host `cores / 2` searches can still take
  most of the pool. So `Repo::with_search_pool_permits` adds one semaphore
  for the metadata reads of all searches' directory opens
  (`--search-pool-permits N|off`, default a quarter of `--meta-pool-size`,
  at least 1). Each open holds up to two connections, so searches hold at
  most half of the pool. The permit is taken inside `Opener::open`, under
  the open-ahead permit the caller may hold, and dropped before the tree
  reads, so it never waits on an open-ahead permit and the two semaphores
  cannot wait on each other. A search waits for a pool permit instead of
  being refused: it already holds its class permit, so the wait is bounded
  by the other searches' reads.
- **The cost per search.** The research found a warm search on all of
  Linux to cost about 0.45 s of CPU, not 20 to 30 s: E1b's 20 to 30 s was
  CPU queueing on two cores. That strengthens the case for admission and
  changes nothing above.
- **`Retry-After`** uses the median of the class's last 64 permit hold
  times, from admission until the response body ends, so it includes
  sending the answer.
- **`Leep-Refused`** was sent as `read-class` only until section 2 was
  built; the body budget's 503 now carries `body-budget`, and admission
  refusals `admission`. The follower's relay already copied
  `Leep-Refused` (section 2, "Forwarded lands"), so the leader's admission
  refusal passes through unchanged.
- **Clients.** `leep` retries a `GET` answered `503` with `Leep-Refused`
  whatever the value, at most `MAX_ATTEMPTS` tries with up to 50% jitter per
  wait, and reports a `Retry-After` over `MAX_RETRY_WAIT`. It goes by the
  header alone, not by the body's code: only a Leep server sets the header,
  and only on a 503 `unavailable`. The final error carries the header's
  value (`refused` in `--json`) and `retry_after_ms`. The MCP server turns
  these retries off and returns a tool error that names the code and the
  header and gives `retry_after` in seconds. `leep-swarm` counts shed reads
  per route, apart from errors and timeouts.
- **Alert and runbook.** `LeepReadsShedding` watches the `search` class
  only, against the search route's request rate, since that is the only
  class built. `LeepServerErrors` subtracts `leep_read_class_shed_total`.
  After E5 and E5b shed 90 to 98% of searches for whole runs that worked
  as designed, the alert also requires the class's permits to complete
  fewer than 2 searches a minute each (`docs/RUNBOOKS.md`,
  LeepReadsShedding): shedding alone is the limit at work, not a fault.
- **Testing.** Router tests on memory stores
  (`crates/leep-server/tests/read_limits.rs`) cover the refusal's shape, the
  release of the permit when a search succeeds, fails, is cancelled by the
  client, times out or has its answer dropped, `off`, and lands, ref reads
  and file reads while every permit is held.
- **Swarm rerun.** The swarm run under "Testing" is done, twice: E5 on
  `718a96a`, and E5b on `bbd3081`, which also derives search rows in level
  batches (`docs/PERFORMANCE.md`, "Search admission and cheaper search
  (E5)" and the E5b section after it). With the default of one search
  permit on two cores, lands/s closed 67% and 59% of E1's gap at 500 and
  2,000 agents in E5, and 56% and 56% in E5b (46% in E5b's lowest round at
  2,000 agents). The criterion is met on the medians of both runs, and no
  land was double or lost in 42 runs. Two permits (`search=2`) closed 48%
  and 45% in E5 and 39% and 49% in E5b. That fails the criterion, and two
  permits land less often than one, so the `search` default stays
  `max(1, cores / 2)`. The E3 runs with `--land-queue-batches` wait for
  section 2.

### Section 2
- **What "batch" means, and the bound.** A batch is what the leader takes
  from the ref's queue in one go: every waiting land, up to the 64-land
  `MAX_BATCH`. Lands that arrive while a batch replays wait for the next
  take. `RefQueue::batches` is the formula of "Bound": the waiting lands
  over 64, rounded up, plus one while a batch replays, and
  `leep_land_queue_batches` reports it. The check differs in one point. A
  land is refused when, admitted, it would wait behind more than `N`
  batches, its own included: `ceil((waiting + 1) / 64) + replaying > N`.
  The text's "already holds `N` batches" would also refuse a land that
  joins a batch still filling. Such a land waits no longer than the lands
  already in that batch, so refusing it bounds nothing. It would also cap
  batches: at `N = 2` one land could wait behind the replaying batch, so
  every batch would hold one land and the bound would cut lands/s instead
  of bounding the wait. As built, `N = 1` admits lands only while no batch
  replays, and `N = 2` admits one full batch behind the replaying one.
  `N = 1` is for tests only: it collapses each batch to about one land.
- **Lands being admitted count.** The check and the enqueue are not one
  step: `get_changeset` runs between them. An admitted land holds a place
  (`RefQueue::reserved`) from the check until it is queued or ends, so
  concurrent arrivals cannot all pass a check made before any of them was
  queued. The place is given back if the request is cancelled or the
  changeset read fails.
- **`Retry-After`** is the time until a slot frees, **not the batches
  ahead times the batch time**. A refused land finds `ahead >= N` batches,
  and each batch the leader finishes frees one, so it waits for
  `ahead + 1 - N` batches (one, unless the bound was lowered meanwhile),
  not for all `ahead`. It is that count times the ref's moving average of
  batch times (each batch weighs 0.2, from its take until it is answered),
  1 s per batch before the first one finishes, rounded up and **clamped to
  1 to 10 s, not 1 to 30 s**. `N` is sized so the whole queue waits less
  than half a client's timeout (15 s at 30 s), so a longer wait would only
  follow a bound set too high. 10 s is section 1's ceiling, `MAX_RETRY_WAIT`,
  so every client that retries refusals waits instead of reporting.
- **A failed land id lookup at a full queue refuses the land** (503 with
  `Leep-Refused: admission`) instead of answering 500, and logs the store
  error at WARN, since the refusal hides it from the client. Nothing was
  done either way, and the resend reads the id again.
- **"Nothing was done" holds per request, not per land.** A follower whose
  forward failed (`Forwarded::Failed`, no answer) sends the land again,
  and that second copy can be refused while the first is still queued on
  the leader and lands. The refusal is still true of the request it
  answers. The client's resend is then answered from the land id's record,
  or, for an unkeyed land, found by the landed-copy scan, so it does not
  land twice.
- **Errors.** A refusal is `leep_core::Error::Refused` (new, not persisted),
  which the server maps to 503 `unavailable` with `Retry-After` and
  `Leep-Refused`, and does not log as a failure. It is not counted in
  `leep_land_total` or `leep_land_duration_seconds`. A keyed land answered
  from its record at a full queue counts in
  `leep_land_answered_from_record_total{original="present"}`.
- **Metrics and alerts.** `leep_land_admission_refused_total{route}`
  (both series from startup) and `leep_land_queue_batches`, the largest
  `RefQueue::batches` over the queues of the process, kept without visiting
  every ref's queue. A forwarded refusal is a 503 in the leader's
  `leep_http_requests_total` and again in the follower's, so
  `LeepServerErrors` and `LeepLandErrors` subtract
  `leep_land_admission_refused_total` and then its `route="forwarded"`
  series a second time. `LeepLandAdmissionRefusing` divides refusals by
  refusals plus `leep_land_total`, which only the batching server records,
  so neither side counts a forwarded land twice.
- **Clients.** `Client::land_resending` resends after any 503 with
  `Leep-Refused` from `/v1/land`, keyed or not, waiting `Retry-After` plus up
  to 50% jitter, at most five times or 60 s of waiting, and says so on
  stderr. These resends do not use up `LAND_RESENDS`. No other `POST` is
  resent, and `Client::land` sends once. With refusal retries off (the MCP
  server) it returns the refusal at once. The MCP land tool reports it as
  section 1's retryable error, not as "the land may have applied".
  `leep-swarm` counts refused lands (`lands not admitted`) and resends them
  without using up the land's tries; `leep-soak` counts `admission_503`
  apart from `shed_503`.
- **Testing.** `cargo test -p leep-derive fault_tests::admission`:
  `admission_refused_lands_nothing` (two servers whose batches race and
  fail commits, sweep), `admission_answers_recorded_land` (one
  `find_lands` and nothing more), `forwarded_land_refused_by_full_leader`
  (one forward, relayed as answered, never batched by the follower),
  `forwarded_lands_refused_under_faults_land_once` (sweep, lost and reset
  forwards), `leader_killed_with_full_queue` (sweep: every agent lands
  within the lease TTL plus 2 s of the takeover, at a bound of 2 with
  more agents than a batch holds) and
  `queued_lands_are_never_dropped_and_off_admits_every_land`, with
  `a_land_cancelled_between_admission_and_enqueue_gives_its_place_back`
  and `an_aborted_leader_stops_counting_its_batch`; `land::tests` cover
  the moving average and `Retry-After`. The two
  `land_check_*` cases belong to section 3. Router tests in
  `crates/leep-server/tests/land_admission.rs` cover the refusal's shape,
  the recorded answer, queued lands, `off`, the metrics and a follower
  relaying a leader's refusal over HTTP. `leep-e2e`'s
  `leep_land_resends_a_land_not_admitted_and_lands_it_once` runs the real
  `leep land` against `--land-queue-batches 1`. The crash test gains
  `killed_server_with_a_full_land_queue_loses_nothing_{sqlite,postgres}`
  with `--land-queue-batches 1`; kills are not synchronized with a full
  queue, but at a bound of 1 the queue is full whenever a batch replays,
  and the test requires refusals. The bound first shipped `off`, as
  "Rollout" says, until E5c below.
- **Default after E5c (2026-10-23).** The swarm with `--land-queue-batches`
  at `off`, 3, 4 and 6 (`docs/PERFORMANCE.md`, "Land admission in the
  swarm (E5c)"; one two-core VPS, Postgres 16, 30 s client timeout, three
  rounds) had no double or lost land in any run. At 500 agents every arm
  landed 27 to 37 times a second and no client timed out. At 2,000 agents
  `off` waited 27 s on average for the batch and resent about 15,000 lands
  per 120 s run; `N = 4` waited 11 s and resent about 250, for about 88k
  refusals that clients sent again. The default is now 4: a land is
  refused only behind more than four full batches (256 lands), out of
  reach below about 200 concurrent writers on one ref. `N = 3` refused
  more at 500 agents (1.3k to 5.3k per run) for no gain there, and `N = 6`
  let the wait at 2,000 agents reach 18 to 20 s. Clients older than #143
  do not resend a refused land; operators set `off` until they are
  upgraded. The rule for other hosts stays "Bound"'s: `N` full batches
  take about half the clients' timeout. `LeepLandAdmissionRefusing` now
  also requires admitted lands (`leep_land_duration_seconds`) to average
  more than 15 s, half the swarm's timeout: with the bound on by default,
  refusing is shedding as designed (E5c at 500 agents refused up to 1.1k
  lands a run at `N = 4` with 4 to 5 s waits), and only a ref whose
  admitted lands still near the timeout needs capacity or a higher `N`.

### Section 3
- **The check in `leep-derive` (2026-12-24).** `Repo::land_check_facts`
  answers what `land_keyed_facts` would; "The route" below serves it. It
  differs from the text above as follows.
  - **One code path.** Each land of a batch attempt and the check run
    `Repo::land_one`: the land id's recorded answer, else the rescue
    (lands only) and `land_step`, under the scope ADR 0069 section 5
    asks for, with the tree of a move to the changeset itself staged. The
    tag and `green/` refusals of `land_enqueue` are one function,
    `land_target_ok`, that both call. The check passes no fast-path map,
    so it always replays the slow way, which ADR 0066 makes byte for
    byte the fast path's.
  - **No row either.** The check runs on `Repo::dry_run`, the handle
    operator reports use, under a staging that is dropped. A derived row
    or tree node a read derives on the way stays in memory, and a write
    the dry run cannot hold (a changeset, a ref, a lease) fails the check.
    So the check writes no derived row at all, where the text above
    allowed those any read writes. It does fill the process's shared
    in-memory caches (ancestry, generations, tree nodes, rows), as any
    read does; they hold only facts fixed by content, true whether or
    not anything the check made is ever stored.
  - **The copy it names is the land's.** A copy takes its author,
    timestamp and message from the changeset it copies and its parent
    from the head, so on an unchanged head the check names the copy the
    land then makes, not "usually a different copy". It is not stored.
  - **`clean` names text no store holds.** A land that answers conflicts
    stores the merged text its `clean` changes name, for the client to
    apply. A check stores none, so those blobs cannot be fetched; a
    client that wants them lands or syncs.
  - **Facts as a land's.** The answer comes with `moved` and `skipped`
    (ADR 0135) for a landed answer, as a land reports them, and with no
    notices: the hooks that send them do not run.
  - **Metrics.** `leep_land_check_total{answer}` counts checks (`landed`,
    `nothing`, `conflicts`, `refused`, `error`); the land's own counters
    and histograms, including the replay ones, the refused text merges
    and the lazy trees a move stages, count lands only.
  - **Tests.** `land_check_tests` checks, then lands, every land of 30
    random histories (`LEEP_LAND_CHECK_SEEDS` for more): stacks on the
    head, on older heads and on landed copies, a policy that refuses some
    lands, land ids sent again and reused, a missing ref, a tag and a
    `green/` ref. The check's answer, `moved` and `skipped` must equal the
    land's but for `attempts`, and the stores (refs, ref log, changesets,
    every derived kind, blobs, land records) must be the same before and
    after each check. Two cases pin the copy id and the unstored merged
    text, and `scope_tests` runs a check on a cold handle that refuses
    unscoped reads. Under a sweep's fence, the check of a land whose
    changeset the sweep condemned leaves it condemned and the stores as
    they were, and the land then rescues it: the check holds no handle
    that writes to the stores.
- **The route (2026-12-25).** `POST /v1/land/check` is served, as the
  text above says, with these differences.
  - **The body.** `LandCheckRequest` is the `LandRequest` flattened, so a
    land's body is a check's, plus an optional `squash { changeset, tip }`
    for `leep land --squash --check`: the squash it would make, not
    stored. Its id must be `changeset` (else 400). The check stages it as
    `POST /v1/changesets?squash_of=tip` would store it, its claim checked
    the same way (400 when it does not hold) and its `squash-of-v1`,
    `squash-looks-v1` and `created-by-v1` rows with it, and the
    `squash-held-v1` entries the create would append for what it holds,
    staged as plain rows (a staging cannot swap a row), so any merge base
    the check computes reads what it would after the create. The claim's
    rescue of `tip` is left out. A squash already stored keeps its own
    rows, as the create would. Staging runs under the check's scope, so
    the create's counters count only creates.
  - **The answer** is `LandAnswer`: `moved` and `skipped` as for a land,
    never `notices`. The session hooks, the review request hooks and the
    review-ref overlap notices of ADR 0140 do not run.
  - **Scopes.** The ref and path scopes of ADR 0112 run as for a land,
    through one function, `land_gate`. For a squash in the body they read
    through the check, so the squash is judged with its creator as the
    stored one would be. The ref scope is also asked first, before the
    body's squash is read: a token that may not land on the ref gets 403
    whatever the body holds, and costs no tree.
  - **The `land_check` class is built**, on by default with half the
    cores, at least one, as section 1 says. A check is a full replay
    bounded by `REPLAY_BUDGET`, outside the queue. The class bounds how
    many run at once, so checks cannot take the cores the land leader
    needs. A full class answers 503 `unavailable` with `Retry-After` and
    `Leep-Refused: read-class` at once, before any read, as for the other
    classes. `--read-concurrency land_check=N|off` sets it.
  - **Not forwarded.** Under coordination (ADR 0056) a check runs on the
    server that receives it; the land queue and lease are not involved.
  - **Tests.** `crates/leep-server/tests/land_check.rs`: who may check,
    an answer equal to the land's with nothing moved or stored, conflicts,
    the refusals with the land's statuses (missing ref, `green/`, tag,
    unknown changeset, ref scope), and a squash in the body: answered
    unstored, within and outside a path scope, a claim that does not hold
    and a body that is not the changeset. `read_limits.rs` holds one
    check in its only permit and sheds the next before it reads anything.
- **The client (2026-12-25).** `leep land --check` and `leep land --squash
  --check` (docs/CLI.md, "Checking a land without landing it") differ
  from the plan above in these ways.
  - **Nothing to land exits 0**, as the land does, with `"would":
    "nothing"` in `--json`. Exit 6 is for `commit`, `amend` and `stash
    push` finding nothing to record (ADR 0034), and a check would widen it.
  - **Local merges.** A squash check does not land clean local merges of
    the target on the branch; it says the land would, names them in
    `would_move_branch`, and checks the squash of the local tip. Telling a
    clean merge from an edited one asks `POST /v1/merge` again, as the land
    does: a clean merge is the changeset already stored, and an edited
    one leaves the server's clean merge stored, unreferenced, before the
    refusal, as it does before the land's.
  - **A new squash needs review.** The check of a squash that is not
    stored says that no review of it can exist yet, and that the land
    would store it first and then wait for its review, without the
    commands that ask for one, which need it stored.
  - **Signatures and claims.** A check loads `--sign`'s key as the land
    does, signs nothing and sends no signature: a refusal for a missing
    one says the check cannot tell. A claim the server will not record
    (the condition `create_claiming` goes on after) says the land would
    store the squash without it and go on, and that the check cannot
    tell the rest. An unstored squash's id holds the time it was made,
    so the land's squash, and its copy, have other ids.
  - **Tests.** `crates/leep-cli/tests/land_check.rs`, against the mock
    server: fast-forward and moved answers with the copy the land then
    makes, a conflict with no markers written, a refusal for review, an
    older server sent nothing, a check under a lost land's id, a squash
    sent unstored and refused for review, local merges left unmoved, and
    nothing to land; every one with the refs, changesets, writes and
    `.leep` unchanged.

## Amendment of 2026-12-27: conflicts first

**Context.** A check of a land that is refused for want of review answers
only the refusal, because the policy runs before the replay. When the land
would also conflict, the author learns of the conflict only after a
reviewer has approved. The fix of the conflict is then a new changeset,
and the approval does not cover it, so review takes a second round.

**Decision.**
- `LandCheckRequest` gains `conflicts_first` (default false, left out of
  the body when false). `LandAnswer` gains `refused: {code, error}`, which
  is left out of the body unless it is set. A server that honours the
  field lists `land-check-conflicts-first` in `GET /v1/ready`.
- In a check asked this way, `land_step` replays the stack even though
  the policy refused it, when all of these hold:
  - the refusal is a `needs review` refusal whose first blocker is a path
    that waits for an approval, not a rejection. The review policy says
    so by kind where it makes the refusal
    (`leep_derive::first_blocker_awaits_approval`), not through the
    refusal's words, which quote paths and `OWNERS` lines;
  - the ref has a head;
  - the land is not a fast-forward.
  If the replay answers conflicts, the check answers them, and the
  refusal goes in `refused` with the code and message the plain check
  would answer.
- In every other case the answer is the refusal exactly as before. That
  covers a clean replay, a replay that fails or runs out of
  `REPLAY_BUDGET`, a rejected path, a bad `OWNERS` line, any other policy,
  a fast-forward and a new ref.
- `leep_land_check_conflicts_first_total{outcome}` counts each such
  replay as `conflicts`, `clean` or `failed`. A failure is also logged at
  warn. `leep_land_check_total` counts the conflicts answer as
  `refused_conflicts`.
- A land never does this. The state that carries the ask is a task-local
  that only the check sets, inside its own `CHECKING` scope.
- The policy names its first blocker only. So the refusal beside the
  conflicts names one changeset and path, and a rejection further down
  the stack shows only once the conflicts are fixed. It is the same
  refusal the plain check gives, and no worse than it: a client must not
  say that an approval is all that is missing.

**Cost.** Such a check replays once, which is the work a check of an
approved land does anyway. It runs in the same `land_check` read class,
under the same replay budget, and stores nothing.

**Clients.** A client that does not know `refused` reads the conflicts as
before. `leep land`, `leep land --squash` and every `leep-mcp` tool that
lands (`leep_commit_and_land`, `leep_resolve_and_land`, `leep_merge`,
`leep_land_squash`) ask
once after a land refused for review, and `leep land --check` and
`leep land --squash --check` send the field. All of them ask only on a
server that lists the feature.
- The ask is bounded at 8 seconds and does not wait out a busy server.
- A check that was sent and failed (5xx, 408, 429, no connection) or got
  no answer in time gives today's text plus one line. Any other 4xx is
  the refusal again and adds nothing, and so does a feature lookup that
  fails or uses up the bound: the server may not know the question.
- Conflicts give both facts with exit 5 and the way to fix the conflicts
  first, and no request for review is offered. The way names what brings
  the target in: `leep sync` for a land onto the working copy's own
  target, `leep merge REF` for one onto another ref. In `leep-mcp` each
  caller says its way: a one-parent changeset the tool made (or
  remembers) is made again on the new head; a merge `leep_merge` made is
  merged again, keeping both parents; a changeset only named is its
  author's to bring up to date; a squash `leep_land_squash` refused is
  brought up to date by merging the target into the review ref and
  landing the squash again, keeping the warning where the target holds
  part of the review ref as a squash. The texts say the refusal is the first
  thing that holds the land back, not that an approval is all that is
  missing.
- Nothing is written to the working copy.
- `leep-mcp` keeps paths and the server's words out of its guidance and
  puts them in a JSON object, at most 50 paths with their full count, and
  marks hidden characters in them as its conflict report does
  (`leep_cli::conflicts_first`; tests in
  `crates/leep-cli/tests/conflicts_first.rs` and leep-mcp's e2e).

**Tests.** `crates/leep-server/tests/land_check.rs` covers:
- a request without the field is answered as before, for a refusal and
  for a conflict, with the request id as the only difference;
- with the field, a refused land that conflicts answers the conflicts
  and the plain check's refusal, and nothing moves;
- with the field, each of these is answered as without it: a clean
  replay, a fast-forward, a bad `OWNERS` line, one whose words are those
  of a waiting path, a replay whose blob reads fail, a rejected path, and
  a rejected path whose name has those words;
- a stack whose newer changeset waits and whose older one is rejected is
  answered with the conflicts first, and shows the rejection once the
  newer one is approved (the first-blocker limit above, on purpose).

`leep-core` checks that both fields are additive.

## Amendment of 2026-12-27: a refusal after a lost forward

"Nothing was done" held per request (section 2 of the implementation
notes): a follower whose forward got no answer sends the land again, and
the leader could refuse that second copy with `Leep-Refused` while the
first was still in its queue. The client read the header as a promise about
its land. An agent that named no land id then made its change again as a
new changeset, which neither a record nor the landed-copy scan ties to the
first, and the work landed twice.

- Once a forward of a land may have reached its server and got no answer
  (it failed after connecting, or a lease change cut it off), a refusal for
  load of any later try of the same request is `503` `unavailable` with
  `Retry-After` and **without** `Leep-Refused`, and its text says that the
  land may have landed (`leep_core::api::UNANSWERED_FORWARD`,
  `Error::Unanswered`). Clients already treat a `503` without the header as
  an answer that may have been lost.
- It holds whoever refuses: the leader, whose answer the follower relays
  (its `429` too, which clients also take as "nothing was done"), or this
  server when it took the lease over in between.
- A forward that never left the follower (the address is not allowed, or
  the connection was refused) changes nothing, and neither does a holder's
  "not the leader": the refusal is relayed as it came.
- Every other answer is relayed unchanged. Known limit: a later try
  answered `401` or `403` (the token was revoked, or the policy changed,
  between the tries) reads as a refusal of the land, though the first copy
  may still land. An agent that gave a `request_id` lands once whatever it
  does next under it; one that gave none has to look in the ref's history
  before it makes the change again.

**Tests.** `fault_tests::admission`:
`a_refusal_after_a_lost_forward_does_not_say_nothing_was_done` (the first
forward fills the leader's queue, loses its answer and lands later) and
`a_new_leaders_own_refusal_after_a_lost_forward_does_not_either`;
`coord::tests::a_refusal_after_an_unanswered_forward_promises_nothing`.

## Amendment, 2026-12-28: every request of a commit waits for room
In a crowd of agents the body budget refuses requests of every kind. A
refused land was sent again for minutes, but `POST /v1/blobs/missing` and
`POST /v1/changesets` failed at the first refusal, a blob upload after three
tries and a `GET` after four. So `leep commit` failed where `leep land` would
have waited, and after a land the working copy could stay behind.

`leep` now sends a request refused with `Leep-Refused: body-budget` again
after `Retry-After` plus up to 50% jitter, until its refused tries and the pauses
after them would pass 300 s, the pauses a refused land has (ADR 0156), then
reports it with that time and that nothing was done. The budget refuses in the middleware, before the
handler of any route, so this is safe for every route, a write too. The 300 s
are for each request, not for the command, and the working copy stays locked
while its command waits. These do not wait: a question that only adds words to
a finished command (notices, what a land or an undo did besides) or a hint to
an error, a read with a short limit of its own (the notes and notices in `leep
status`; `leep note list` waits), and the reads of `leep watch`.

A commit's own files can be what fills the budget: up to 32 go at once, and on
a slow line each holds its room for minutes. So a refused upload does not keep
its place among them while it waits, and a refusal halves how many go at once,
as a `429` does; before, a `503` narrowed nothing. The number does not grow
again within the command. A file's 300 s do not count its time in line
behind the commit's other files. The server refuses without reading
the body, so a refusal can be lost with its connection; after a first one was
seen, a lost upload goes again in up to two more rounds, and then is reported
as the lost connection it is. The git mirror's uploads go one by
one and wait like any other request.

**What a refused upload costs.** The server refuses at the head of a request,
so `leep` stops after what was already on its way: 0.2 MiB of a 256 MiB file
on a line of 20 Mbit/s and 0.5 MiB on one of 100 Mbit/s, 40 ms there and back. nginx as
installed takes the whole body before it asks the server
(`proxy_request_buffering on`), so there every try costs the whole file, and a
try each second or so for 300 s would be up to 60 GB for that file. So when a
body of 4 MiB or more had gone out before its refusal came, `leep` pauses at
least twice as long as the try took, doubling each time, at most 40 s and up to
half more by the jitter, which spreads clients refused together. It also stops
once it has sent 2 GiB of one file again. A 256 MiB file is then sent at most
about five times at 100 Mbit/s and eight at 1 Gbit/s. `leep` tells such a front
from a long line by a small question, `GET /v1/health`, sent after the refusal:
the refusal of a new connection takes a few round trips and at most about five
times as long as that, a body that went out more. The price is that a file may
go up to a minute after there is room, so a proxy should pass bodies on as they
come (docs/DEPLOY.md). No request that exists asks for the room of a body
without sending it: a read counts 1 MiB and is refused only when less than
that is left.

The rest is as before:

- a `503` without the header is not waited on, but for a blob upload, which
  has three tries within 10 s when the answer states a pause;
- an expensive read at its class's limit is a person's search and is tried
  for about 30 s;
- the MCP server hands the refusal to the agent at once, an upload's after
  the same three tries;
- with a tokens file, a token past its quarter of the budget gets a `429`,
  and a commit still fails on that at once: this does not help one token that
  many agents share (the next amendment does).

**Why there are so many refusals.** In the runs of 20,000 below, over 95 % of
those that gave up did so on a `GET`. A connection's idle timeout wraps the
body so that the server cannot see that there is none, and each read is
charged 1 MiB, as a body of unknown length is, so about 1,000 reads fill the
budget. Charging them less is a change of its own, to be measured with the
memory of the answers.

**Measured.** 20,000 agents that keep `leep`'s rules, all at once on default
settings, eight runs each way (four with a create and a land, four with one
request for both): before, 8,874 to 9,618 landed and the rest gave up; now
all of them do. The times of the two cannot be compared: before, the crowd
was over in under 31 s because more than half of it had left; now the last
agent is in after 69 to 88 s.

What it costs everyone else was measured with 19,500 agents that never give
up and 500 others among them, ten rounds each way. More agents land, so a
little more work is done, and in neither case is the difference told apart
from the noise, nor shown to be nothing:

| The 500 | Failed before | Failed after | Last of the 19,500, later by |
|---|---|---|---|
| agents with these rules | 184 to 308 a run | none | 2.2 s (95 % range -1.1 to 5.5, of about 62 s) |
| the real `leep` | 478 of 5,000 | none | 7.7 s (-2.9 to 18.3), later in seven of ten rounds |

Three more rounds with the real `leep` at `--max-connections 25000`: 2, 74 and
34 of 500 failed before, none after; the last of the others was in after 104,
123 and 151 s before, and 100, 97 and 111 s after.

## Amendment, 2026-12-28: a token past its share says so
One token may hold a share of the body budget: a quarter, or the largest of
`--max-blob-bytes` and `--max-json-body-bytes` if that is more, so that every
body the server takes can get in. A fleet of agents often shares one token.
Past the share the answer was a `429` like that of a rate limit, so a commit in
such a fleet still failed at its first refusal. That `429` is given at the same
place as the budget's `503`, before the handler, and now carries
`Leep-Refused: body-budget` too. `leep` waits for it in the same way.

The share itself is unchanged, and with it what it promises the others: the
rest of the budget. That is three quarters by default (1 GiB, blobs up to 256
MiB) and half with a budget of 512 MiB. With a cap as large as the budget the
share is all of it, and one token can hold up every other, as it could before;
only a fleet on that token now keeps asking for minutes where it gave up.

Every other `429` (rate and concurrency limits, notes, sign-in) stays without
the header: it asks a client to send less, and waiting it out would be a way
around it. A client older than this reads the header on a `503` only and
treats this `429` as before; a newer client against an older server sees no
header and does the same.

One land is not waited for. A server that passes a land on to the one
coordinating the ref, gets no answer, sends it again and is then refused by
that one answers `503` without the header (the amendment of 2026-12-27), for
this `429` as for the budget's `503`: the first try may have landed, so nobody
can say that nothing was done. `leep` sends such a land a few times more under
its land id and then reports the error.

The MCP server still does not wait: on this `429` a read has its four tries
and an upload or another write one, so agents that share a token over MCP
still fail at the first refused write. They need tokens of their own.

**Measured.** Agents that keep `leep`'s rules, all at once on one token, each
with one commit and one land, default settings, four rounds each way:

| Agents | Client and server | Did not get in, each round | Last one in after, average |
|---|---|---|---|
| 1,000 | before both amendments | 0, 12, 0, 0 | 2.28 s |
| 1,000 | with the one above | 0, 0, 0, 2 | 2.28 s |
| 1,000 | with this one | none | 2.40 s |
| 3,000 | before both amendments | 10, 138, 148, 24 | 6.68 s |
| 3,000 | with the one above | 115, 186, 1, 90 | 6.53 s |
| 3,000 | with this one | none | 7.11 s |

Against the amendment above alone, the last of 1,000 was in about 0.1 s later
(four rounds are too few to be sure) and the last of 3,000 about 0.6 s later,
with every agent in instead of up to 186 missing. A second token working at
the same time was never refused.

## Amendment of 2026-12-29: a search waits for the index without its permit

A search without a `Leep-Indexing` header, from a client older than ADR
0058, `curl` or a script, waits up to `--index-wait` for an index that is
behind. It held its `search` permit all that time while it used no core.
With half as many permits as cores, one or two such searches had every
other search refused for up to 10 s, also those that could be answered at
once from stored rows or an older changeset, and `--index-waiters` (64) was
never reached.

- Such a search gives its permit back for the wait
  (`leep_derive::indexing::SearchPlace`) and takes one again before it goes
  on: to answer, or to scan with the larger budgets.
- To take one it waits for the next permit that frees, ahead of new
  searches, which only try. This is the one place where a request queues
  for a class. It forms after the waits, also when the index did not catch
  up, since the scan with the larger budgets needs a permit too; while it
  lasts, new searches are refused. The wait is at most `--index-wait` again
  and ends a second before the request's time is up, and the request keeps
  its waiter's place meanwhile, so at most `--index-waiters` queue.
  Refusing it at once instead would throw away a wait the class itself had
  let in.
- Without a permit by then it is refused as by a full class: `503`
  `unavailable`, `Retry-After`, `Leep-Refused: read-class`, counted in
  `leep_read_class_shed_total`.
- The wait counts neither in `leep_read_class_in_flight` nor in the time
  that `Retry-After` is worked out from. A search refused after its wait
  leaves no time there at all: a few milliseconds would pull the median
  down and call clients back too early.
- A blame or a filtered log still holds its permit while it waits (ADR
  0074).

**Tests.** `crates/leep-server/tests/indexing.rs`:
`a_search_that_waits_for_the_index_leaves_its_place_to_others`,
`a_search_takes_the_next_place_that_frees_after_its_wait`,
`a_search_holds_its_place_after_its_wait`,
`searches_that_queue_for_a_place_count_as_index_waiters`,
`a_search_stops_queueing_before_its_request_times_out`,
`a_search_without_a_place_after_its_wait_is_refused` and
`a_search_cancelled_in_its_wait_gives_back_no_place_twice`; in
`crates/leep-server/src/read_limits.rs`
`a_wait_without_the_permit_is_not_recorded`.
