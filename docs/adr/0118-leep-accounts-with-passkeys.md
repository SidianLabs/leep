# 0118. Leep accounts with passkeys
Status: Proposed
Date: 2026-12-13

Builds on [0117](0117-github-login-and-signed-tokens.md).

## Context
ADR 0117 lets people log in with GitHub: GitHub vouches for who they are
and their organization membership, once, and everything after (signed
tokens, agents, revocation) is Leep's own. That excludes people without a
GitHub account, ties access to GitHub's availability and policies at login
time, and leaves membership in GitHub's hands. An operator should be able
to run Leep with its own accounts and no outside identity provider.

## Decision
**An account service.** One small service per operator (`leep-accounts`,
behind the same gateway at `/auth/`) holds accounts in its own database:
`accounts` (id, handle, display name, email, role, created, disabled),
`passkeys` (credential id, public key, sign counter, account, name, last
used), `invites` (code digest, role, expiry, used by) and an append-only
`audit` log. It holds the token signing key; the repository servers keep
only verifying (ADR 0117), so accounts add no state to them.

**Passkeys, no passwords.** Registration and sign-in are WebAuthn
(platform authenticators such as Touch ID, Face ID and Windows Hello, or
security keys), user verification required, resident keys preferred, the
relying party the operator's domain. The service stores public keys only:
there is no password to leak, phish or reset.

**Joining by invite.** An admin (an account with role `admin`, the first
one made with `leep-accounts bootstrap`) creates an invite: a single-use
link with a role and an expiry, sent by any channel. Opening it registers a
passkey and creates the account. Self sign-up is off unless the operator
allows an email domain.

**CLI login.** `leep auth login` keeps its device flow: the server returns
a URL and a short code, the person opens `/auth/device`, signs in with a
passkey and approves the code, and the CLI receives a signed token as in
ADR 0117. With both providers configured, the page offers either; the
token is the same kind, so nothing downstream changes. Accounts and GitHub
users are distinct namespaces (`gh:` is not needed while names stay
unique: the service refuses a handle a GitHub login already holds).

**Recovery.** Each account may register several passkeys and should; a
lost device is removed from the account page. Losing all of them falls
back to an email link to the verified address that allows registering one
new passkey, rate limited and audited; admins can also issue a recovery
invite for an existing account.

**Admin.** A web page lists accounts, passkeys, live agent subtrees and
invites; disabling an account adds its name to the signed revocation list
that every server reads (ADR 0117), so it takes effect on the next reload,
and further logins are refused at once.

## Consequences
- Leep runs with no outside identity provider; GitHub becomes optional.
- One more service to run and back up, with the signing key in it; its
  database is small and its outage stops only new logins.
- Email delivery is needed for recovery links (Cloudflare Email or SMTP).
- Passkeys need a secure context: the account pages are served over HTTPS
  on the operator's domain, and the relying party id cannot change later
  without re-registering every passkey.
