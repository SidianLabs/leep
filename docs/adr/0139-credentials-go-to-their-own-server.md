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
- **Redirects** keep their rule (`redirect.rs`), now for every request:
  followed only to the same address or its upgrade to `https`; anywhere
  else fails before anything is sent.
- `leep auth login`, `auth status` and `auth agent` take the same rules
  for the headers and the tokens they send; `leep config server URL`
  treats the new address as the folder's own, and never sends the
  folder's or the agent's token to it.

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
