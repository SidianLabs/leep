# 0136. LEEP_SERVER against the working copy's own server
Status: Proposed
Date: 2026-12-23

## Context
`--server` was declared with clap's `env = "LEEP_SERVER"`, so the flag and
the variable were one value, and either overrode the server a working copy
recorded in `.leep/config.json` without a word. A shell or agent
environment that exports `LEEP_SERVER` for one server, run in a checkout
of another, sent that checkout's commits, lands and branch moves to the
wrong server, and read its files from there. Nothing said so: the
command succeeded against whichever server answered.

The token went with it. The token a command sends is picked as `--token`,
`LEEP_TOKEN`, the agent environment's token file, the working copy's
`config.json` token, then the stored login for the server in use, so a
token meant for one server can reach another.

## Decision
Commit 1 (this change):

- **The flag and the variable are told apart.** `--server` no longer
  reads `LEEP_SERVER`; the CLI reads the variable itself and knows which
  of the two named the server. `--server` is always meant: it is never
  checked against the working copy.
- **Compared as typed may differ.** A working copy's server and
  `LEEP_SERVER` match when they name the same address: scheme and host
  without case, a default port as no port, no trailing slash, the same
  path prefix; credentials, query and fragment are not part of it. An
  `https` address matches a recorded `http` one of the same host and port,
  since the request then goes to the same server encrypted; a recorded
  `https` with an `http` variable does not, since that sends it in the
  clear.
- **Writes refuse, reads warn.** In a working copy whose server
  `LEEP_SERVER` does not match, and without `--server`, a command that
  writes to the server (`private::writes`: commit, land, branch, tag,
  undo, review decisions, ...) or writes working files or folders from
  what the server answers (checkout, switch, restore, reset, sync, apply,
  bisect, the `--abort` forms, `workspace add` and `remove`, `stash drop`)
  refuses before any request, exit 1, code `server_mismatch`, naming both
  addresses and what to do: `--server` to mean that server, unset
  `LEEP_SERVER`, or `leep config server URL`. Every other command goes on
  as before, reading from `LEEP_SERVER`, after one warning on stderr; its
  stdout and exit code are unchanged. The list is an exhaustive match, so
  a new command has to choose.
- **Never shown with credentials.** Both addresses go through
  `redact::url` in the refusal, the warning and `whoami`.
- **Moving a working copy is explicit.** `leep config server URL` records
  a new address, under the working copy lock. It refuses when the working
  copy has no base, and when the new address does not have the base
  changeset, so it cannot point a checkout at an unrelated server. The
  probe sends `LEEP_TOKEN` or the stored login for the new address, never
  the token in `config.json`; when `config.json` keeps a token, a note
  says it will now go to the new address. `--global` and `--unset` are
  refused.
- **`whoami`** shows the recorded server and whether `LEEP_SERVER`
  differs (`local.recorded_server`, `local.server_mismatch`).
- **Workspaces** record the origin's server, not the one in effect, and
  `workspace add` and `remove` refuse on a mismatch.
- **The e2e harness** strips `LEEP_TOKEN` and `LEEP_EXTRA_HEADERS` from the
  commands it runs, as it already did `LEEP_SERVER`, so a developer's
  environment cannot send their token to a test server.

## Open until commit 2
The token is still picked without regard to the server it goes to.
`LEEP_TOKEN`, `LEEP_EXTRA_HEADERS` and a working copy's `config.json`
token are sent to whichever server the command uses: with `--server`
another address, after `leep config server`, or in a read that warned.
Commit 2 would send a working copy's token only to its recorded server,
and is a change to token handling: it waits for the maintainer's
agreement, and this ADR stays Proposed until then.

## Consequences
- A script that relied on `LEEP_SERVER` silently overriding a checkout's
  server now fails on writes. It passes `--server` instead, which says what
  it means.
- `LEEP_SERVER` set to the server every working copy uses (the common case
  for agents) changes nothing.
- A read under a mismatch still reads the other server; the warning is the
  only change, so no script's output breaks.

## Not chosen
- **Refusing reads too.** Breaks scripts that read across servers on
  purpose with the variable; a warning on stderr is enough to notice.
- **Preferring the working copy's server over the variable.** Silently
  ignoring an explicit setting is the same surprise the other way round.
- **Comparing the strings exactly.** A trailing slash or a host's case
  would refuse the same server.
