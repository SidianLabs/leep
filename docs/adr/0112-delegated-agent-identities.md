# 0112. Delegated agent identities
Status: Superseded in part by 0119 (storage, listing, revocation: children are signed tokens carrying these grants)
Date: 2026-12-12

Amends [0007](0007-token-authentication.md). Its grants, narrowing and
scopes stand; how children are stored, listed and revoked is superseded by
[0119](0119-agent-identities-as-signed-tokens.md).

## Context
Every identity is a tokens-file entry ([ADR 0007](0007-token-authentication.md)),
made by hand with `leep-server gen-token` and loaded on SIGHUP. An
orchestrator agent that starts hundreds of workers cannot give them
identities, so operators hand out shared tokens, and identities collide. In
wave 7 two agents ran as one principal: a review request went to nobody,
and `leep who --overlaps` offered to end the other agent's live session.
The token's name is the only identity the server vouches for (the ref log
actor, the changeset creator, the requester and reviewer), so a shared
token makes all of those lie.

## Decision
**The `spawn` grant.** A tokens-file entry may carry `"spawn": true` (it
needs role `write`, and its name may not contain `/`). A principal with the
grant calls `POST /v1/agents` with `{name, ttl, role, refs, paths, checks,
review, spawn}` and gets back, once, a fresh 32-byte token for the child
identity `<parent>/<name>`. Only the token's blake3 digest is stored, in the
metadata store's `agent_identities` table (migration 0012, SQLite and
Postgres), never in the tokens file: a spawn needs no reload and no
operator.

**Grants never widen.** Every identity has grants: role, ref patterns
(`refs`: exact names or a prefix ending in `*`; empty means every ref),
path scopes (`paths`: a file or a directory and all under it; empty means
every path), check names it may post, whether it may review and whether it
may spawn, and an expiry. A tokens-file entry has the same grants from its
fields (`refs`, `paths`, `checks`, `review`, `spawn`, `expires`). A child
asks for any subset of its parent's (`leep_core::agent::narrow`):
absent `role`, `refs` and `paths` inherit the parent's; absent `checks`,
`review` and `spawn` grant nothing; `ttl` defaults to an hour and stops at
the parent's expiry, and an explicit `ttl` that outlives the parent is
refused. Anything wider is a 422 whose text starts with
`spawn would widen grants (<rule>)`, the rule being `role`, `refs`,
`paths`, `checks`, `review`, `spawn` or `expiry`. Names are one segment,
`[a-z0-9][a-z0-9-]{0,47}`, at most 8 levels below the root, and at most
1024 live children per parent.

**Authentication.** The middleware scans the tokens file first, comparing
every digest in constant time without early exit, as before. A token that
matches no entry is looked up by digest in the identity table (an index
lookup; the stored digest is compared again in constant time). A found
identity is refused, 401 `token_revoked`, when it or an ancestor was
revoked, or its root entry is gone, expired or no longer has `spawn`; 401
`token_expired` once its own expiry passes. Its effective grants are the
stored ones intersected with its root entry's as the file says now, so an
operator who narrows a root narrows its whole lineage on the next request.
A delegated identity is always `kind: agent`, and inherits its parent's
`author`. `GET /v1/whoami` adds `lineage` (root first, self last), `grants`
and `expires`.

**Revocation and expiry.** `DELETE /v1/agents/{name}` (a full name or one
relative to the caller) revokes a descendant of the caller and every
descendant of it in one statement over the name's key range
(`name >= 'x/' AND name < 'x0'`; Postgres compares bytewise with
`COLLATE "C"`). An identity cannot revoke outside its own lineage; such a
name reads as 404, like an unknown one. Revocation and expiry take effect
on the next request: nothing is cached. `GET /v1/agents` lists the caller's
descendants, revoked and expired ones too, with a `state`.

**Scopes.** Ref patterns are enforced at `POST /v1/land` (the target ref),
ref CAS and `rebase-onto` (`POST /v1/refs/{name}`) and checks post (some
ref the poster's patterns match must hold the changeset; green refs are
promoted only for policy refs it covers). Path scopes are enforced at land,
ref CAS and, since 2026-12-17, the base of a `rebase-onto`, over the
changesets the new head brings that the caller or one
of its descendants created (the `created-by` record, ADR 0086). Any other
creator's changeset is not held to the scope: this caller did not write it.
A copy the server made by rebasing counts as its original's creator's
(amended 2026-12-17). Since [0126](0126-path-scopes-hold-for-a-root.md) the
work of every identity under the caller's root counts; the walk goes on
below other creators' changesets, down to what the target ref already holds,
or what the default ref holds if no land policy applies to the target; and a
merge made under that root must be a clean merge outside the scope.
Refusals are 403 `out_of_scope` and name the identity, the scope and the path
or ref.

**GitHub logins.** A spawn may carry `github`, a GitHub login the
identity stands for, stored and listed but granting nothing, so the git
mirror can map logins to identities (ADR 0114). `review_for` (ADR 0063) is
a grant like the others: a child has it only if its parent does.

**Audit.** Every spawn and revoke is an event (`agent.spawned`,
`agent.revoked`, ADR 0099) whose principal is the actor (the parent, or
the revoker) and whose subject is `agent:<name>`. Rows are never deleted:
`parent`, `created`, `revoked` and `revoked_by` are the durable record,
which is why a name, once used, is never used again (409).

## Consequences
- An orchestrator with one `spawn` token gives each worker a distinct,
  short-lived, narrower identity, so the ref log, created-by records,
  review requests and sessions name the worker.
- Each request with a non-file token costs one indexed read of the
  metadata store. Unknown tokens cost the same read, so a flood of bad
  tokens reaches the database; the per-token limits cannot apply before
  authentication. Front the server with a proxy limit if that matters.
- Delegated identities are not backed up: a snapshot restore clears the
  table, which ends every delegated token. Orchestrators spawn again.
- Rows accumulate (one per spawn, forever). A retention sweep that deletes
  rows long expired or revoked is future work; until then names stay
  unique for good.
- A path-scoped identity may land changesets other principals created
  (they are not its writing), and may not land a merge that writes outside
  its scope; its parent, whose scope is wider, can.
- Delegated reviewers count: a live identity with the `review` grant
  whose root entry may still write, review and spawn is a reviewer like a
  tokens-file entry (`ReviewService::all_reviewers`, read on every
  judgement, so a revoke counts at once). Its verdicts are looked up in
  batches, for every live delegated reviewer (amended 2026-12-17). Who may
  approve whose changeset across a lineage (not its own, its ancestors'
  or its descendants') is ADR 0113's rule.
- Tokens-file names may no longer contain `/`, which is reserved for
  delegated names, so a name's first segment is always its root.
- Postgres was not exercised in this change's local run (no
  `LEEP_TEST_POSTGRES_URL`); the contract test runs there in CI.
