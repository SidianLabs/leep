# 0113. Review lineage rule and stale sessions
Status: Accepted
Date: 2026-12-12

Amends [0011](0011-review-service.md) (who may give a verdict),
[0086](0086-review-requests-and-creators.md) (who may be asked),
[0095](0095-coordination-state.md) and [0096](0096-overlap-notices-and-duplicate-flags.md) (which
sessions warn). Builds on 0112 (delegated agent identities).

## Context
With delegated identities (0112) an orchestrator spawns workers named
`<parent>/<name>`. Nothing stopped an identity from approving its own
changeset, and with spawning the same author could approve itself through a
parent or a child: the orchestrator approves what its worker wrote, which
is the same agent system judging its own work.

Sessions had a second problem. A session idle for hours (an agent that
died, or finished and never landed) kept raising `[claimed]` notices on its
paths until it expired after 24 hours. Agents saw claims from earlier waves
on files nobody was touching. And `who --overlaps` offered to end "another
session of yours" by principal alone; when two agents shared one token it
offered one agent the other's live session.

## Decision

### 1. Lineage is read from the name
A delegated identity is named `<parent>/<name>`, so `a/b/c`'s ancestors are
`a` and `a/b`, its descendants are `a/b/c/*`, and its siblings are `a/b/*`.
`leep_core::lineage` holds the pure functions; no store lookup is needed,
and the rule holds the same for file tokens named that way.

### 2. Verdicts
`POST /v1/changesets/{id}/reviews` refuses an approve or reject when the
reviewer is the changeset's creator, an ancestor or a descendant of it, and
a sibling when the review policy sets `"lineage": {"siblings": true}`. The
creator is the server-recorded `created-by-v1` principal, through server
rebases; the free-form `author` field is never read, since a client writes
it. A changeset with no creator row (stored without authentication) is not
refused. The answer is 403 with code `review_lineage` and a message that
ends `(review lineage rule: self|ancestor|descendant|sibling)`. Nothing is
stored. A withdrawal is never refused: it only takes a verdict back.

### 3. Review requests
`POST /v1/review-requests` refuses a named reviewer of the creator's
lineage the same way, up front, instead of opening a request nobody may
answer. Default reviewers (owners of pending paths) of that lineage are
left out.

### 4. Stale sessions
An `idle` session last heard from at least `--session-stale-after` ago
(default 2 hours, `off` to disable) is stale. A stale session raises no path
notices, claims included; `SessionEntry` gains `stale` (omitted when
false), `leep who` lists stale sessions last under their own line, and they
still expire after 24 hours as before. Duplicate-by-task-key notices are
unchanged: a stale duplicate is still worth knowing about.

### 5. Ending sessions is not suggested by principal
`who` and `who --overlaps` no longer suggest `leep session end N` for
another session of the same principal: it runs under a different agent
session key, which may be another agent sharing the token. They mark it
`(your principal, another agent session "KEY")`. `who --overlaps` hides
overlaps with the principal's stale or ended sessions (`--own` shows them),
no longer merely idle ones: an agent thinking for ten minutes is still at
work.

### 6. `review inbox --mine` looks back a day
`--mine` lists open requests made within `--since` (default 24 hours; 0 for
any age; `--all` lifts the default), and says when older ones were left
out. Without `--mine` there is no default window: what waits for a reviewer
waits however old it is (and requests expire after 3 days, 0110).

## Consequences
- An orchestrator's workers cannot approve each other's work only when
  `lineage.siblings` is set; by default they can, as two people on one team
  can. Operators who treat a whole spawned tree as one author set it.
- The rule reads lineage from names, so a root token whose name contains
  `/` would be taken as a child; 0112 forbids `/` in file token names.
- Older servers ignore none of this silently: they refuse a policy file with
  `lineage` (unknown field), and never send `stale`.
- No persisted format changed. The API adds an error code, one optional
  field and one policy key.
