# 0119. Agent identities as signed tokens
Status: Accepted
Date: 2026-12-13

Supersedes the storage, listing and revocation parts of
[0112](0112-delegated-agent-identities.md); its grants, narrowing rules and
scope enforcement stand. Amends [0117](0117-github-login-and-signed-tokens.md).

## Context
Two designs gave agents identities of their own. ADR 0112 stores each child
in one repository server's metadata store, with grants (role, ref patterns,
path scopes, checks, `review`, `spawn`, `review_for`) and a revoke by the
parent; a child spawned there exists on that repository only. ADR 0117
signs stateless `leep1.` tokens that every server holding the public key
accepts, but its agents carry only a role and `review`, and a child of a
tokens-file entry was refused on use (its root is a file name). An operator
with one server per repository (20 at Sidian) wants an agent spawned once
to work on every repository, with 0112's limits.

## Decision
**One identity model: signed tokens with grants as claims.** A signed
token's claims gain `grants` (`refs`, `paths`, `checks`, `spawn`,
`review_for`; `role` and `review` stay top-level as 0117 put them) and `fr`,
set when the lineage's root is a tokens-file entry. A token without
`grants`, as 0117 issued them, may spawn and is otherwise unrestricted, so
every `leep1.` token the live servers issued keeps verifying and doing what
it did. File tokens are unchanged. Old servers ignore the new claims: deploy
every server before issuing scoped tokens.

**Spawning.** `POST /v1/auth/agent` and `POST /v1/agents` take one path: the
caller needs the `spawn` grant (a tokens-file entry with `"spawn": true`, a
GitHub login with role `write`, or a parent that granted it); the child's
grants are 0112's `narrow` of the caller's (never wider, refused naming the
rule); the child is `<caller>/<name>`, at most 8 levels deep, kind `agent`,
with the caller's `author`. The server that holds the signing key signs it;
no server stores it. Each endpoint keeps its own defaults and answers:
`/v1/agents` answers 0112's `SpawnAgentResponse` (201; `ttl` defaults to an
hour and may not outlive the parent; absent `spawn` grants none; widening
is 422), `/v1/auth/agent` answers 0117's `IssuedToken` (a day by default,
clamped to the caller's expiry; absent `spawn` is the caller's when the
child writes; widening is 403). Both log `agent.spawned` on the repository
asked, with the parent as actor. A name may be issued again: nothing
records it, so 0112's never-reuse rule and its 1024-live-children cap go.
`leep agent spawn` keeps working through `/v1/agents`; `leep auth agent`
through `/v1/auth/agent`.

**Verification.** A `leep1.` token's signature, expiry and the revoked list
are checked as in 0117. Then its root: a token whose first name segment is
a tokens-file name must carry `fr`, and works only while that entry exists,
has not expired and may spawn; its grants are intersected with the entry's
as the file says now (0112's rule, now without a store). A token with `fr`
whose root is no longer a file name, or without `fr` whose root is one, is
`token_revoked`. Ref and path scopes and check names are then enforced as
0112 enforces them, from the token.

**Revocation is 0117's list.** `signed.revoked` names (a name revokes its
subtree) and `jti:<id>`s, reloaded on SIGHUP; removing a root entry or its
`spawn` ends its whole lineage. `GET /v1/agents` and `DELETE
/v1/agents/{name}` answer 410 saying so: nothing is stored to list or
revoke, and `leep whoami` shows a token's own grants and lineage.

**Revoking by id reaches children (amended 2026-12-17).** A child's token
carries `ancestors`, the `jti`s of the signed tokens above it, root first (at
most 8, the nesting limit), and a token is revoked when any of them is
listed. The claim is optional: a token with nothing above it has none, and a
child issued by a server that does not write it yet is reached by name only,
until it expires. A server from before the claim ignores it when it verifies a
token, so while old and new servers both verify, an id stops children on the
new ones only. Upgrade all of them before relying on it, and list the name
until then.

**What an id ends of stored verdicts.** The server holds one token for each
name, the `delegated-reviewer-v1` row's: of those the name has reviewed with,
the one that expires last. An id ends the name's verdicts only when it is that
token's, or one above it. To be sure of ending a name's verdicts, list the
name.

That row has no room for the ids above its token and postcard cannot add a
field, so a second row, `delegated-reviewer-ancestors-v1`, holds them, keyed
by the token's `jti`, not by the name. It says what is above that one token
and is never changed, so a crash after writing one for a newer token of the
same name leaves the older token's in place. It is written first: a crash
between the two leaves a row nobody reads. One that does not decode, or names
more than 8 ids, counts as absent and is logged, and `verify` reports it.

A verdict stops counting when that token expires, so the row is of no use
after that. It carries the expiry, and each new row removes those among the
next 100 keys whose token expired more than a day ago, as the roster's rows
are removed and on the same assumption about clocks (below): a row removed
too early is one whose ancestors, revoked by id, no longer end its verdicts.
What stays is about a row per token that reviewed and expired less than a day
ago or not yet: at 10,000 reviewing agents a day with tokens of a day, some
20,000 rows of about 75 bytes plus the key, and 33 bytes more for each further
ancestor.

An older server neither writes this row nor reads it, and may replace a name's
`delegated-reviewer-v1` row with one for a token whose ancestors nobody
recorded. So while any server that stores or judges reviews is older, list the
name.

**Delegated reviewers.** A delegated identity's verdict is stored like any
review, keyed by its name. When one is posted with a token holding the
`review` grant, the server also writes a `delegated-reviewer-v1` row (name,
the token's expiry and `jti`), so the review service can find whose
verdicts to read without a store of identities. The 0112 rule stands: the
verdict counts while that token is live and unrevoked (by name, subtree or
`jti`) and the root entry may still write, review and spawn, checked on
every read. A review request may name any delegated identity under such a
root; whether it holds the grant is known only when it posts. The lineage
rules of 0113 read the names the verified tokens carry, unchanged.

**The 0012 table.** `agent_identities` (migration 0012) is no longer read or
written. Applied migrations are never edited; the table stays until a later
migration drops it, which no reader blocks. Its store code in `leep-meta`
is left for that change.

## Consequences
- An orchestrator spawns a worker once and the worker's token, with its
  scopes, works on every repository server that lists the key; no
  per-repository state, no database read per request.
- A parent can no longer revoke its child itself; the operator's list and
  short lifetimes (an hour by default from `/v1/agents`) are the limits.
- A tokens-file entry without `"spawn": true` may no longer delegate
  through `/v1/auth/agent`, which 0117 let any token do: add the grant to
  entries that should.
- Children of tokens-file entries now work (0117 refused them on use).
- A server without a signing key verifies agent tokens but spawns none:
  `/v1/agents` answers 404 `login_unavailable` there, as `/v1/auth/agent`
  does.
- The reviewer roster is one row per delegated reviewer whose token is live
  or expired less than a day ago. Each new row removes the older ones among
  the next 100 keys, which are hashes, so no job scans the table. The day is
  by the clock of the server that writes the new row, and assumes servers
  over one database agree to within it: a writer more than a day ahead, or
  one whose clock is later stepped back by more than a day, can remove the
  row of a reviewer whose token is still live, and that reviewer's verdicts
  then do not count until they post again. A day is far more than clocks
  that are kept in step differ by, and costs only a day's rows. A row that
  does not decode is never removed, and is read and skipped each time: a
  newer server may have written it.
- A judgement reads every live reviewer, however many, and once for all the
  origins it compares (amended 2026-12-17; it read at most 4096 rows, again
  for each origin, and none were removed). Medians on a local Postgres 16,
  release build, with 1, 4096 and 10,000 live delegated reviewers: a land
  onto a ref that requires review took 3, 14 and 33 ms, one that compares 16
  reviewed origins 14, 136 and 352 ms, and listing 50 review requests 47,
  454 and 1,058 ms. The last two look up each reviewer's verdict on each
  changeset, so they grow with both.
- Signed GitHub logins and their agents are still not reviewers for review
  policies (0117); only lineages under tokens-file entries are.
