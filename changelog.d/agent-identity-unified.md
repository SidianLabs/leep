### Agent identities are signed tokens that carry their grants
- **Changed.** A child identity made with `POST /v1/agents` (`leep agent
  spawn`) or `POST /v1/auth/agent` (`leep auth agent`) is now one kind of
  token: a signed `leep1.` token whose claims carry ADR 0112's grants (ref
  patterns, path scopes, checks, `review`, `spawn`, `review_for`), so a
  worker spawned once works, with the same limits, on every server that
  lists the signing key; no server stores it (ADR 0119).
- **Changed.** Delegating needs the `spawn` grant on both endpoints; a
  tokens-file entry that should delegate needs `"spawn": true`. GitHub
  logins with role write may spawn.
- **Changed.** Revocation is the tokens file's `signed.revoked` list (a
  name revokes its subtree; `jti:<id>` one token). `GET /v1/agents` and
  `DELETE /v1/agents/{name}` answer 410 saying so, and the
  `agent_identities` table of migration 0012 is no longer used.
- **Fixed.** A signed child of a tokens-file entry (`ci/runner`) was refused
  on every request; it now works while the entry exists, has not expired
  and may spawn, and never does more than the entry may now.
- **Added.** A delegated identity's review is found through a
  `delegated-reviewer-v1` row written when it posts one, and counts while
  its token is live, unrevoked and its root may review and spawn.
- **Tests.** Spawn, narrowing, scopes, the file-root rule, revocation by
  name and `jti`, delegated reviewers across servers, and tokens issued
  before ADR 0119 still verifying.
