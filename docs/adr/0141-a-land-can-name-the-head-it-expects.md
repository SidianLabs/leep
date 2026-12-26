# 0141. A land can name the head it expects
Status: Accepted. Amended 2026-12-25: the CLI ("The CLI"). Amended
2026-12-26: `leep land REV` without `--expect-*` ("A named revision
without an expected head").
Date: 2026-12-25

## Context
A reviewer clears a change "for this tip, on main at X". Today nothing
holds a land to X. The worker compares main with X by hand and then
lands. If main moves between that check and the land, the server
rebases onto the new head (ADR 0066) or lands on top of it, and only a
note says so. `land --squash --exact` checks on the client, before it
sends, so it has the same gap. The ref CAS (`POST /v1/refs/{name}` with
`expected`) has an expected value, but it is not a land: no land id, no
stack replay, no land ref-log entry, no land notices or follow-ups.
`retry` on a 409 and `POST /v1/land/check` (ADR 0060 section 3) both
answer before the land, so both can be stale by the time the land runs.
Only the land step can compare the head with the one the caller expects,
at the moment it moves the ref. Two ROADMAP items ask for this: "The
server checks the ref ids the land expects" and "`leep land` of a named
revision, with no working copy". This ADR covers the server part.

## Decision
- **The field.** `LandRequest` gains `expect`. Each case is written out:
  - field absent: no expectation, as today;
  - `"expect": {"head": "<id>"}`: the ref's head must be that changeset;
  - `"expect": "absent"`: the ref must not exist.

  `"expect": null` is a 400, as is any other value (`"none"`, `"Absent"`,
  `{"head": null}`, a short id, an object with other fields), so a null
  can never silently become "no expectation". In Rust it is
  `enum ExpectedHead { Absent, Head(ChangesetId) }`, externally tagged, in
  `Option<ExpectedHead>` with `#[serde(default)]` and a deserializer that
  refuses null. It is wire-only: no stored type and no hash changes, and
  the ref log does not record it. `expect` without `land_id` is a 400 (see
  "Land ids first"). `"absent"` with `create: false` is a 400, because it
  asks for a land that cannot happen.
- **Where it is checked.** In `land_one`, the one step that lone lands,
  batch members and land checks all run. It comes after the land-id
  record and before the rescue, the replay and the policy. The head it
  compares is the head this member would land on: the ref's head for the
  first member of a batch attempt, and the previous member's result for a
  later one. A mismatch is the member's answer. Its replay never runs, so
  it stages, stores and moves nothing, and the other members of the batch
  go on. The land fast path (ADR 0066, `--land-fast-path`), which copies a
  land onto the head without a three-way merge, runs inside the replay,
  after the comparison, so it never lands past it; the tests run with the
  fast path on and off.
- **The refusal.** 409 with code `head_moved` and `retry: false`.
  Resending cannot help: the caller must read the ref and decide again.
  The message names the ref and the head the caller sent (`"main" is not
  at <id>, where the land expected it; nothing was done: read the ref and
  decide again`), or says the ref exists where the land expected it not
  to. It never names the ref's actual head.
  - An older CLI maps any 409 to a lost race: exit 5, and `retryable:
    true` in `--json`; it resends only GETs by itself. It never sends
    `expect` and never calls the new route, so it cannot meet this
    refusal.
  - A CLI from today on reads the body's `retry: false` and stops with
    exit 5, `retryable: false`.
- **Land ids first.** A land whose id the ref already recorded answers from
  the record before `expect` is compared, as a resend does today
  (`recorded_step`). A client whose answer was lost sends the same land
  again, and by then main has moved because of that very land; without
  this, it would get a 409 for its own land. That is why `expect` needs a
  land id: without one, a resend after the head moved can only be refused.
  Where the record lookup failed, keyed lands are held and not replayed
  (today's `hold_keyed`), so `expect` is never compared without the
  record.
- **Order of refusals, and why.**
  1. Scope and grants (403, `land_gate`), in the handler, before anything
     is queued. A caller without the right to land on the ref is refused
     before the server reads anything of that ref for it, so it cannot
     learn the head, not even "matches or not".
  2. The land-id record (above).
  3. `expect` (409 `head_moved`).
  4. The land policy (`needs_review`, `not_signed`, required checks; 422),
     inside the replay step.

  The head check comes before the policy because a stale request must be
  decided again whatever the policy says. A caller who satisfies the
  review for a request aimed at an old head would only meet the 409 next.
  The head check is also an exact comparison, while the policy can call
  the review service. A caller who may land on the ref may also read it,
  so the order of 3 and 4 tells it nothing it could not read. That holds
  only because `may_read` says yes to every token today (grants limit
  writes only, ADR 0112). When read scopes come, this order must be
  looked at again: a token that may land on a ref but not read it would
  learn from a 409 that the head is not the one it sent.
- **Batches.** Two members that expect the same head: the first lands, and
  the second sees the first's result as its head and gets the 409. A
  batch attempt whose CAS loses to another server starts again from the
  new head, and a member's `expect` is compared again there. On a
  pipelined batch (ADR 0072), a refusal made against the speculative head
  of the batch ahead is an answer like the others of that attempt: it is
  given only after the batch ahead commits, and it is computed again if
  that batch is discarded.
- **Land checks.** `POST /v1/land/check` takes the same field (its body
  holds the fields of `LandRequest`) and runs the same `land_one`, so it
  gives the same 409 for the same state. Its answer adds
  `expect_checked: true` when the body had `expect`, so a client can tell
  a server that compared it from one before this ADR, which ignores the
  field and leaves `expect_checked` out.
- **Older servers, and the route.** An older server drops unknown fields
  (ADR 0057), so `expect` sent to it on `POST /v1/land` would land
  unchecked. A client cannot rule that out by asking for features first,
  because during a rolling upgrade behind a load balancer the next request
  may reach another server. So a land with `expect` goes to a new route,
  `POST /v1/land/expect`, which takes the same `LandRequest` body and
  requires `expect`. An older server answers 404 there, and nothing lands.
  A 404 alone is not proof of an older server, though: the route itself
  answers 404 for an unknown changeset, and a proxy may answer 404 too.
  So every answer the server's router makes on the route carries
  `Leep-Land-Expect: 1`, set by its outermost layer (400, 401 and the
  host check's 403 included). A 404 without it comes from something that
  does not have the route; a 404 with it is the route's own answer. Some
  answers are made outside the router and lack the header: hyper's own
  answers at the connection level (a request it cannot parse, headers too
  large), a dropped connection, and whatever sits in front of the server.
  Hyper's answers are never a 404. A proxy's 404 without the header is
  treated as an older server's: refused, which is right, because nothing
  reached the route and nothing landed. On a new server, `POST /v1/land` honours `expect` too, from
  the same code, but no client of ours sends it there (a test reads every
  `LandRequest` the CLI and MCP server build). `GET /v1/ready` lists the
  feature `land-expect`.
- **Coordinated lands (ADR 0056).** A follower forwards a land to the
  holder of the ref's lease. The lease already has `meta`, which is empty
  for lands until now and which followers do not read. A server from this
  ADR on writes `land-expect` there when it takes a land lease
  (`meta` is a comma-separated list; a follower looks for the entry).
  Taking a lease writes the claimant's `meta` over the row's; renewing
  leaves it. So an older server that takes the lease over writes `""`,
  and a newer one writes `land-expect` again. A follower holding a land
  with `expect` forwards it to `v1/land/expect`, and only to a holder
  whose lease `meta` lists `land-expect`. Otherwise it answers 503 with
  `Leep-Refused: land-expect` and `Retry-After`: "the server coordinating
  main does not check expected heads yet; nothing was done", and sends
  nothing. Even if `meta` were wrong, an older holder answers 404 without
  `Leep-Land-Expect` on the route, and nothing lands; the follower relays
  that as the same 503, not as a 404. A 404 that carries the header is
  relayed as it is. Older followers ignore `meta` (`forward_to` checks the
  protocol only), and the lease `protocol` stays 1, so lands without
  `expect` keep forwarding across versions as before. The follower counts
  both refusals in `leep_land_expect_refused_total` (`reason` `lease` or
  `holder`), which `LeepServerErrors` and `LeepLandErrors` subtract, so a
  rolling upgrade pages nobody; `LeepLandErrors` counts 5xx on both land
  routes. A balancer rule that sends lands to one instance names both
  paths, `/v1/land` and `/v1/land/expect`.

## The CLI (amendment of 2026-12-25)
`leep land REV --ref REF --expect-head ID|absent` and
`leep land REV --ref REF --expect-parent` land a revision only on the
head named, through `POST /v1/land/expect`, and never send `expect` to
`POST /v1/land`. `--expect-head` takes only hex digits, and the full id
resolved must start with them, so a ref named like an id cannot stand in
for one. `--expect-parent` expects REV's first parent (with `--squash`,
the squash's own parent). Exit 5 covers a head that moved and a content
conflict alike; `--json` tells them apart by `server_code` `head_moved`.
The refusal's hint points to `leep reflog REF`, which shows `landed REV`
when a land of it went through before its process died (rebased or
not): run again with a new land id, it is refused.
A squash whose land got no answer keeps its land id in the working copy
and is sent again under it without comparing the head first: the server
answers from its record of that id before it compares. When the try
whose answer was lost did not expect that head (the same command run
first without `--expect-*`), the record answers "landed" for a land that
was never compared; the CLI sees it because the landed changeset's first
parent is not the head expected, says it landed earlier without this
check, and exits 1. A new land id is never made for it, as that could
land it twice.
A 404 without `Leep-Land-Expect` after an earlier attempt that timed out
or got no answer, in the same run or in an earlier run whose land id the
working copy kept, says the outcome is unknown and keeps the id: the
earlier attempt may have landed on an upgraded server before the resend
reached an older one. A redirect the client refuses and a 503 refusal
after such an attempt say the same: this try landed nothing, the earlier
one is unknown. `leep land REV` keeps no id in a working copy, so there
the hint points to `leep reflog REF`, and names the run's land id for
`--land-id`. A redirect of `POST /v1/land/expect` is followed only to a path that also ends in `/v1/land/expect`, so nothing
in front can turn it into an uncompared `POST /v1/land`.
A squash's land answered "landed" with `moved: false` was compared now
(it names the head or a changeset the head holds), so it is never taken
for an uncompared earlier land. If the read that tells them apart fails
after the land, the command still finishes as landed, says it could not
tell and how to look, and exits 1.
The REV form needs no working copy (server and token as for any command)
and leaves one alone. Each `leep land` flag with `--expect-*`:

| Flag | With REV | With `--squash` | Why |
|---|---|---|---|
| `REV` | required | refused (clap) | the squash is the branch's, made here |
| `--ref` | required | required (as for every squash) | never taken from a working copy |
| `--create` | allowed (`absent` needs it) | refused (as for every squash) | |
| `--check` | allowed | allowed | the same `expect` to `POST /v1/land/check`; an answer without `expect_checked: true` is exit 1 |
| `--squash` | refused | | REV is landed as it is |
| `--exact` | refused (needs `--squash`) | allowed; `--expect-parent` implies it | |
| `--against-old-base` | refused (needs `--squash`) | refused | it builds on another head than the one expected |
| `-m`, `-F`, `--trailer`, `--author` | refused (need `--squash`) | allowed | |
| `--sign`, `--agent-model`, `--agent-session`, `--agent-prompt`, `--agent-tests` | ignored, as by a plain land | allowed | they also come from the environment (`LEEP_SIGNING_KEY`, `LEEP_AGENT_*`), where refusing them would refuse every land of an agent; nothing is made |
| global `--json`, `--server`, `--token` | allowed | allowed | |
| `--land-id ID` | allowed | refused (needs REV) | the id the caller keeps for the retries of one land (below) |
| none of REV and `--squash` (a plain land) | | | `--expect-*` refused: a plain land moves and carries the working copy |

### A named revision without an expected head (amendment of 2026-12-26)
`leep land REV --ref REF` no longer needs `--expect-*`: without them it
sends `POST /v1/land`, as any land, and the server replays REV onto the
head if the head moved. This is the ROADMAP item "`leep land` of a named
revision, with no working copy": a CI job or an agent elsewhere holds only
an id. Everything else in the table above holds; `--expect-*` stay the
way to land only on a head that was checked.
- `--ref` is always required and nothing is guessed: a missing ref is
  exit 4 without `--create`, even `main` of an empty repository.
- Before anything is sent (and with `--check`), the CLI reads the
  changesets of REV's first-parent chain that are not in REF's history,
  down to where the chain joins it: one log page of REV (1000 entries, a small
  read), the merge base of REV and the head, and, when the chain does not
  hold that base (the branch merged REF), the first member the head holds,
  found by halving with merge-base requests. More than REV alone is listed
  on stderr, at most 20 with author and subject, then a count; `--json`
  has `stack`. `land_stack.rs` stops sooner, at a member REF already has
  as a copy (a rebased land), and lands only those above it; finding that
  here would cost a request per member, so the list says what is true of
  it (not in REF's history) and that a copy is not landed again. If any of those reads fails, nothing is sent. A REV that
  shares no history with REF is refused: it would replay all of its
  history onto REF.
- Land ids: each run makes one, unless `--land-id` gives it (32 to 64
  lowercase hex digits, checked before any request). It belongs to one
  revision and one ref, and a caller keeps it for the retries of that land
  only. When the outcome is unknown (`outcome_unknown` in `land.rs`, with
  a given id counted as kept), the error names the id in its hint and as
  `land_id` in `--json`; `--json` names it on success too. Run again with
  it, the land is answered from the record (ADR 0057) and lands once. A
  derived id (as the MCP server makes one from `request_id`) is not made:
  the same REV landed again on the same ref after a revert would be
  answered from the old record and move nothing.
- Without the id, a rerun has only the server's landed-copy scan: a REV
  the ref holds is answered `REF already holds ID`, exit 0, but a rebased
  copy is found only near the head.
- Left out: `--squash` without a working copy (a lost answer needs the
  squash's id kept, and `land_merges` moves the branch), a derived land id,
  and an MCP tool that lands an existing changeset.

## Consequences
- "Land it for this tip, on main at X" can be checked by the server, and
  by `leep land REV --ref main --expect-head X` (above).
- To land exactly the tree that was checked, a caller expects the head the
  changeset sits on: the land is then a fast-forward or refused. Expecting
  a later head allows a replay onto exactly that head, and onto no other.
- While the leader of a ref is older, lands with `expect` on that ref are
  refused with 503, and nothing lands. Other lands are unaffected.
- A land with `expect` must carry a land id; today's CLI always sends one.
- The policy order rests on every token reading every ref; read scopes
  must revisit it.

## Tests
- JSON: the exact text of the three cases decodes to the three values and
  encodes back to the same text. `null`, `"none"`, `"Absent"`,
  `{"head": null}`, a short id, extra fields and `{}` are refused.
  `expect` without `land_id`, `"absent"` with `create: false`, and the new
  route without `expect` are 400.
- A land with a matching head lands; with another head it gets 409
  `head_moved` and `retry: false`, nothing is stored, and the message does
  not contain the actual head. With `absent`, it lands on a missing ref
  and gets 409 on an existing one. With the fast path on and off.
- The header: the route's own 404 (unknown changeset), its 400 and its 401
  carry `Leep-Land-Expect`; an unknown route's 404 does not.
- Land ids first: a land with `expect` lands, and is sent again with the
  same id after main moved. It gets the recorded answer, not a 409.
- Order: a token whose scope refuses the ref gets 403, not 409, whether
  the head matches or not. On a ref that requires signatures, an unsigned
  land gets 409 when the head differs and 422 `not_signed` when it
  matches; with a refuse-all policy, the same in `leep-derive`.
- Batch: three members in one batch, the first two expecting the same
  head; the first lands, the second gets 409 and stores nothing, the third
  (no `expect`) lands. With the fast path on and off.
- Land check: the same field gives a 409 body equal to the land's, and
  `expect_checked: true` when it would land; absent without `expect`.
- `POST /v1/land` honours `expect` (no `Leep-Land-Expect` header there),
  and no `LandRequest` the CLI or MCP server builds sets it.
- Coordinated: a follower whose leader's lease `meta` lacks `land-expect`
  answers 503 `Leep-Refused: land-expect` and forwards nothing; with the
  entry it forwards; without `expect` it forwards either way. A lease the
  server takes says `land-expect`. A holder's 404 without the header is
  relayed as that 503, and one with the header as the 404.
- Faults: a land fault sweep of agents that send `expect`, some right and
  some stale, through three servers. A refused land has no record and is
  not in `main`, even after a try that may have landed; no land is lost
  or doubled (`LEEP_FAULT_SEEDS=300`). Then the SIGKILL crash test.
