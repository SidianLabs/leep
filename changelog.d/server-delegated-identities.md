### Delegated agent identities
- **Added.** A tokens-file entry with `"spawn": true` can create child
  identities, `<parent>/<name>`, with `POST /v1/agents`; each gets its own
  token, shown once and stored only as a digest in the metadata store
  (migration 0012), so no tokens-file edit or reload is needed. A child's
  grants (role, ref patterns, path scopes, checks, review, spawn, expiry)
  are never wider than its parent's; a request for more is refused with
  the rule it broke (ADR 0112).
- **Added.** `GET /v1/agents` lists an identity's descendants and
  `DELETE /v1/agents/{name}` revokes one together with all of its own;
  revocation and expiry take effect on the next request. Spawns and
  revokes are `agent.spawned` / `agent.revoked` events.
- **Added.** Tokens-file entries may carry `refs` (ref patterns) and
  `paths` (path scopes), enforced at land, ref moves and checks posts with
  403 `out_of_scope`. `GET /v1/whoami` adds `lineage`, `grants` and
  `expires`; error code `token_revoked` (401) is new.
- **Added.** A live delegated identity with the `review` grant reviews
  like a tokens-file reviewer: its verdicts count and it may be asked for
  a review, until it is revoked or expires.
- **Changed.** Tokens-file names may no longer contain `/`, reserved for
  delegated identities.
