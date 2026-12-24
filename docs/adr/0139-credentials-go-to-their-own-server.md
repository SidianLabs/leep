# 0139. Credentials go only to their own server
Status: Proposed
Date: 2026-12-24

## Context
ADR 0136 made writes refuse when `LEEP_SERVER` is not a working copy's
own server, but left reads going on, and `--server` is always meant. The
credentials did not follow: a command picks its token as `--token`,
`LEEP_TOKEN`, the agent environment's token file, the working copy's
`config.json` token, then the login saved for the server in use, and
sends `LEEP_EXTRA_HEADERS` (a gateway's secret) with every request. So
`leep --server http://elsewhere log`, or a read with a stray
`LEEP_SERVER`, sent the folder's token, the agent token and the gateway
headers to a server they were never meant for. `leep clone` and `leep
init` sent the agent token of whatever agent environment was around.

## Decision
- **Each credential has an owner.** `LEEP_TOKEN` and `LEEP_EXTRA_HEADERS`
  are set together with `LEEP_SERVER`, so they belong to the server it
  names; with it unset, to the working copy's server; outside a working
  copy, to the server the command names (so `LEEP_TOKEN=... leep clone
  URL` keeps working). The working copy's token belongs to its server.
  The agent token belongs to the server `leep env set --token-stdin` (or
  `--token-file`) recorded with it (`token_server` in `agent.json`); a
  file from before records none, and inside a working copy the token then
  goes on to the folder's own server, so existing folders keep working,
  while `leep init` and `leep clone` hold it back. The saved login is
  looked up by the address in use, so it is always that server's; the
  rule for saved logins stays (a login saved for `https://h` serves
  `https://h/leep`). `--token`, typed for this one command, goes wherever
  the command goes.
- **Owner and server compared as ADR 0136 compares** (`server_match::same`):
  scheme and host without case, default port as no port, no trailing
  slash, and the path prefix is part of the address (`https://h/leep` and
  `https://h/other` are two servers). No names are resolved. `https` for
  an `http` owner counts as the same server; the other way round never
  does, so what belongs to an `https` address does not go out over
  `http`, also not on a first request that would be redirected to
  `https`.
- **The order stays**: `--token`, `LEEP_TOKEN`, the agent token, the
  folder's token, the saved login; each but the first and the last is
  skipped where it does not belong. The agent token file is read only
  when it is the one used.
- **Said once.** One line on stderr per command, at its first request to
  the server (a command that asks none says nothing), names the kinds
  held back and the addresses they are for, never a value or a header
  name:
  `leep: not sending LEEP_TOKEN and this folder's token to URL: they are
  for URL (this folder's server); --token sends a token to it`. A token
  held back behind one that is used anyway is not named; the headers,
  which went with every request before, always are. If the server then
  answers 401 or 403, the error's hint names them again, and `--json`
  adds `held_back` (`env_token`, `agent_token`, `folder_token`,
  `extra_headers`) to the error document. Standard output is unchanged.
  A command that asks several servers (`leep auth status`) says it once,
  for all of them.
- **Redirects** keep their rule (`redirect.rs`), now for every request:
  followed only on the same scheme, host and port, or the upgrade from
  `http` to `https` there; anywhere else fails before anything is sent.
  A redirect goes by host: it is followed even where it changes the path,
  so a server's redirect from `https://h/leep` to `https://h/other` takes
  the credentials along, although the two are different addresses above.
  `leep upgrade` likewise compares only scheme, host and port.
- **`leep auth`** takes the same rules for what it sends. `auth status`
  asks every saved login's server, which the user did not name, so what
  belongs to "the server the command names" is fixed once for the whole
  command: the server `LEEP_SERVER` names, else the working copy's, else
  the one `--server` names, else none, and then `LEEP_TOKEN` and
  `LEEP_EXTRA_HEADERS` go to no saved server. A login whose server then
  refuses says that `LEEP_EXTRA_HEADERS` was not sent there, and names
  the owner used and why, or says there is none. `auth login` and `auth
  agent` say what they hold back, and name it when they are refused.
- **`leep config server URL`** treats the new address as the folder's
  own and never sends the folder's or the agent's token to it. While
  `LEEP_SERVER` still names the old address, `LEEP_TOKEN` and the headers
  are held back from the new one; that is said, and a refusal's hint
  names them and that `LEEP_SERVER` points elsewhere.

What else sends any of these, and where:
- `leep upgrade` sends what the rules above let go to the server in use,
  only to that server's origin, only over `https` or to `localhost`, and
  not after a redirect leaves it.
- The version check (ADR 0120) makes no request of its own: it reads the
  server's answers to the command's requests.
- The git mirror (`leep-git`) takes its server from `--server` or
  `LEEP_SERVER` and its token from `--token-file` or `LEEP_TOKEN`, and
  sends `LEEP_EXTRA_HEADERS`, all to that one server; the GitHub token
  goes only to the GitHub API.
- `leep-mcp` takes `LEEP_SERVER` with `LEEP_TOKEN` or the login saved for
  it, and sends `LEEP_EXTRA_HEADERS`, all to that server.
Each of these is configured with its server, so their credentials have
no other owner; they are unchanged.

## Consequences
- A set-up that exports `LEEP_TOKEN` for one server and works in a
  folder of another now sends it only where `LEEP_SERVER` points, or to
  the folder's server when `LEEP_SERVER` is unset. A command that needed
  the token elsewhere says what it held back and takes `--token`.
- `agent.json` gains the optional `token_server`; an older leep ignores
  it, and drops it when it rewrites the file, after which the token is
  sent to the folder's own server, as before.
- Nothing changes on the wire or on the server.

## Known limit
A folder somebody else prepared (an unpacked archive with a `.leep`
inside) controls both `.leep/config.json` and `.leep/agent.json`. Its
`token_file` may name any owner-only file of the user, and its `server`
or `token_server` any address, so the first line of that file is sent
there as a token; `LEEP_TOKEN`, with `LEEP_SERVER` unset, goes to the
folder's server the same way. This was so before this change, which does
not close it: the rules above trust a folder's own records. A later
change is to accept a `token_file` only where the user's own
configuration records it with its server.
