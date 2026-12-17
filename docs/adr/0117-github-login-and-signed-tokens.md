# 0117. GitHub login and signed tokens
Status: Accepted, amended by 0119
Date: 2026-12-12

Builds on [0007](0007-token-authentication.md) and
[0116](0116-auth-login-and-identity-keys.md) (its phases 2 and 3, in a
simpler form). Amended by [0119](0119-agent-identities-as-signed-tokens.md):
agent tokens carry 0112's grants as claims, delegating needs the `spawn`
grant, and children of tokens-file entries work.

## Context
Every identity is a tokens-file entry an operator makes by hand and
someone carries to the machine. That does not scale to people on many
machines, let alone thousands of agents, and an operator who runs many
repository servers (20 at Sidian, one per repository) wants one login to
cover all of them. ADR 0112 lets an identity spawn children, but stores
them in one server's database, so a child exists on one repository only.

## Decision
**Signed tokens.** A token may be `leep1.<claims>.<signature>`: base64url
JSON claims (`sub`, `role`, `kind`, `author`, `iat`, `exp`, `jti`, `kid`,
`review`, `gh`) and an Ed25519 signature over `leep1.<claims>`. A server
checks it with a public key from the tokens file's new `signed` section,
with no database, so every server that lists the key accepts every token
the key signed. Servers that also hold the private key (`signing_key_file`,
beside the tokens file, owner-only) issue tokens; the others only verify.
The middleware tries the signature first for a `leep1.` token and falls
back to the file's digests for any other, so file tokens keep working.

**GitHub login.** `GET /v1/auth/config` (public) names the GitHub OAuth
app's client id and who may log in. `leep auth login` runs GitHub's device
flow: it shows a one-time code and opens github.com/login/device, where the
person approves with their own GitHub session (and its 2FA). The CLI sends
the GitHub token once to `POST /v1/auth/github` (public), which reads
`/user` and admits the person if any configured rule holds: their login is
in `github.users`, they are an active member of `github.org`, or they have
write access to `github.repo` (`/repos/<owner>/<name>` as they see it). The
repository rule suits an operator whose GitHub owner is a user account, not
an organization: access follows the repository's collaborators. An admitted
person gets a human token named after their lowercased login, with role
`github.role` (default `write`), for `human_ttl_days` (default 30). The
GitHub token is discarded by both sides. `--with-token` and `--paste`
remain, for CI and servers without a GitHub app.

The GitHub token must have been issued to the operator's own app (amended
2026-12-17): GitHub's answer to `/user` names the app in
`X-OAuth-Client-Id`, and the server refuses the login unless that is
`github.client_id`. It costs no extra request and no secret. What is known of
the header is one observation, on 2026-12-17: the answer to `GET /user` for a
token of the GitHub CLI's OAuth app carried it. Other kinds of token, and
Leep's own app, were not tried. If GitHub drops
the header, the fallback is its documented check, `POST
/applications/{client_id}/token`, which needs the app's client secret on every
server that issues tokens.

A login is good on every server that shares the key, whatever that server's
own `github` rule says. A possible later step is an audience: a name in the
`signed` section, carried as an optional claim, that a server with another
name refuses.

The exchange needs no token and calls GitHub, so the server caps it as a
whole (amended 2026-12-17): 60 a minute and 32 at once, then 429 with
`Retry-After`. `github.logins_per_minute` and `github.logins_at_once` change
that. Behind a proxy all clients share one peer address, so there is no limit
per address unless the operator names the header their proxy sets
(`github.client_address_header`); each address then gets
`github.logins_per_minute_per_address`, 20 by default, and what it is refused
does not count against the server's cap, nor does a login refused because too
many are in progress count against either. Trusting such a header unasked would
let a client choose its own address. The cost: an attempt counts before GitHub
has judged it, so on a server without that header one client can use up the
cap and hold off everyone's logins while it goes on. Tokens already issued are
not affected. Naming the header, or a limit by address at the proxy, is what
prevents it. A login refused because too many are in progress spends nothing,
so while every slot is busy a client without a token can send any number of
them and no limit slows it. Each gets a 429 at once and none reaches GitHub;
logins that are admitted stay capped per minute.

**Agents.** `POST /v1/auth/agent` (`leep auth agent <name>`) issues a child
token `<caller>/<name>` to any authenticated caller, signed tokens and file
tokens alike: kind `agent`, role and review no wider than the caller's,
lifetime one day by default, 30 days at most and never past the caller's
expiry, at most 8 levels deep. An orchestrator logs in once and gives each
of its agents its own short-lived identity, valid on every server, without
the operator or a shared token.

**Revocation.** `signed.revoked` lists names and `jti:<id>`s; a name
revokes its whole subtree (`alice/w1` revokes `alice/w1/*`, not
`alice/w10`). It reloads with the tokens file on SIGHUP. A signed name whose
first segment is a tokens-file name is refused, so a GitHub login can never
pose as a file identity, and a login colliding with one is refused (409).
Expiry is the other limit: human tokens last a month, agents a day.

## Consequences
- Setting up a machine is `leep auth login` and a browser click; setting up
  an agent is one command by whoever runs it.
- The operator creates one GitHub OAuth app (device flow enabled; its client
  id is public, no client secret is used) and one key pair, and lists the
  public key in the tokens file every server reads.
- The private key is a single point of trust: it signs every login. ADR
  0116's offline root key (signing per-host keys) is the next step;
  `kid` already lets keys rotate (list old and new, sign with the new).
- Signed principals are not in the tokens file, so they are not reviewers
  for review policies, have no per-token rate limits (server defaults
  apply), and post no checks. Reviews by signed humans need a later change.
- Revocation is a list the operator edits; nothing tracks every issued
  token (the server keeps no state), so lifetimes stay short.
