# 0116. Logging in, and a key for every identity
Status: Accepted (phase 1); phase 2 done by ADR 0117 with GitHub login; phases 3–4 proposed
Date: 2026-12-12

Builds on [0007](0007-token-authentication.md), [0010](0010-signed-changesets.md)
and 0112 (delegated agent identities, on `review/server-delegated-identities`).

## Context
Setting up Leep on a new machine (done on a Windows PC on 12 Dec) took an
operator issuing a token over SSH, the token being carried to the machine by
hand, and an environment variable. A token lives in the environment or in
one working copy's `.leep/config.json`, so every new checkout needs it
again, and there is no command that says who you are logged in as.

Requests carry bearer tokens: a token that leaks can be replayed until
someone revokes it. Commits may be signed with an author key (ADR 0010), but
that key is not tied to the identity the server knows, so a signature says
"this key signed" and not "this agent, spawned by this team, of this org".

## Decision
Four phases. Each stands on its own and keeps everything before it working.

**1. A per-user credential store and `leep auth` (built now).** Tokens are
kept in `hosts.json` next to the user config file
(`$XDG_CONFIG_HOME/leep/`, `%APPDATA%\leep\` on Windows, else
`~/.config/leep/`), created owner-only (0600 on unix) and refused on load if
other users can read it, like a signing key. Each entry is keyed by a server
URL without a trailing slash; by default `login` stores the origin
(`https://leep.sidian.dev`), so one login covers every repository a host
serves, and `--exact` stores the full repository URL. A lookup takes the
longest stored key that is a prefix of the server URL at a path boundary.
The token for a command is, in order: `--token`, `LEEP_TOKEN`, the working
copy's `.leep/config.json`, then the store.
- `leep auth login [--with-token] [--exact]` reads the token from stdin
  (`--with-token`, for scripts and CI) or prompts for it without echo,
  checks it with `GET /v1/whoami`, and only then stores it. An unknown token
  is refused and nothing is written.
- `leep auth status` lists the stored hosts and asks each who the token is;
  it says which token a command here would use and where it comes from.
- `leep auth logout` removes the server's entry. `leep auth token` prints
  it, for scripts (`LEEP_TOKEN=$(leep auth token)`).

**2. Browser login (`leep auth login` with no token).** When the server
offers it, the CLI calls `POST /v1/auth/device` and prints a URL and a short
code. A person opens `<server>/device` (behind the operator's single sign-on,
Cloudflare Access at Sidian), checks the code and approves; the server mints
a delegated identity under a root the operator chose (ADR 0112) and returns
its token to the polling CLI once. No operator, no SSH, no token in a chat.

**3. A key pair for every identity.** At spawn or login the client makes an
Ed25519 key pair and sends only the public key; the server records it on the
identity, and the parent identity signs the child's public key (a
certificate naming the child, its grants and its expiry). Requests are then
signed per RFC 9421 (HTTP message signatures) with that key, not sent with a
bearer secret, so a captured request cannot be replayed and the private key
never leaves the machine. Commit signatures are checked against the
identity's key, so `leep log` can show "signed by `org/team/agent-7`".
Revocation stays on the server (ADR 0112): a certificate cannot be withdrawn
offline, so every check also asks the identity table, and keys are short-
lived.

**4. An org root key, kept offline.** It signs a small number of
intermediate keys (one per team or host) and is used for nothing else, so a
leaked daily key never compromises the org. This is what lets a third party
verify a commit chain to an org without trusting the server.

## Consequences
- After phase 1, setting up a machine is: install, `leep auth login`, then
  `leep init` anywhere without a token on the command line or in the
  environment.
- The store holds secrets in a plain file, as `gh` does without a keychain.
  An OS keychain backend can replace the file later behind the same
  commands.
- Phases 3 and 4 change the wire protocol and need a server that accepts
  signed requests; bearer tokens stay accepted until every client has moved.
