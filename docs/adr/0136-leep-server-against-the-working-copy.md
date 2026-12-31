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
  of the two named the server. `--server` is always meant: it is not
  checked against the working copy, except by `workspace add` (below).
- **Compared as typed may differ.** A working copy's server and
  `LEEP_SERVER` match when they name the same address: scheme and host
  without case, a default port as no port, no trailing slash, the same
  path prefix; credentials, query and fragment are not part of it. Names
  are not resolved: `localhost` and `127.0.0.1` are two servers, the safe
  side. An `https` address matches a recorded `http` one of the same host
  and port, since the request then goes to the same server encrypted; a
  recorded `https` with an `http` variable does not, since that sends it
  in the clear.
- **Writes refuse, reads warn.** In a working copy whose server
  `LEEP_SERVER` does not match, and without `--server`, a command that
  writes to the server (`private::writes`: commit, land, branch, tag,
  undo, review decisions, checks post, sessions, notes, work start, agent
  spawn and revoke, ...) or writes working files or folders from what the
  server answers (checkout, switch, restore, reset, sync, apply, `resolve
  --ours`/`--theirs`, bisect, the `--abort` forms, `workspace add` and
  `remove`, `stash drop`) refuses before any request, exit 1, code
  `server_mismatch`, naming both addresses and what to do: `--server` to
  mean that server, unset `LEEP_SERVER`, or `leep config server URL`.
  Every other command dispatched after the check goes on as before,
  reading from `LEEP_SERVER`, after one warning on stderr; its stdout and
  exit code are unchanged. The list is an exhaustive match
  (`server_match::refuses`), so a new command has to choose.
- **A working copy that cannot be read cannot be shown to match.** One
  that is found (a `.leep` directory) but whose `config.json` or
  `state.json` does not read, or a current directory that cannot be read,
  makes the commands above refuse, as a private checkout's writes do
  (`private::marked_here`), and the others warn. Outside a working copy
  nothing is checked: there is no recorded server to compare with.
  *Amended 2026-12-31:* the commands that also work outside a working
  copy (`log`, `show`, `cat`, `refs`, `reflog`, `undo`, the review
  commands and the like) no longer warn and read on here. In a working
  copy that cannot be read they fail with its error before anything is
  sent, with or without `LEEP_SERVER`: reading on, they answered for the
  server's `main` in place of the working copy's ref, and `undo` with no
  ref moved `main`.
  An explicit `--server` fails there too, and the error says to run the
  command from outside the working copy to ask the server alone. The
  commands that take a default from the working copy (`session start`,
  `session update` with no session key, `end` and `show` with no id or
  session key, `who
  --overlaps` with no session key, `note add` with no `--at`, `note list`
  and `context` with no `--ref`, `work start`) fail the same way; those
  that take only extras from it (`whoami`, `watch`, `session list`,
  `who`, notes by id) go on without them, after one warning naming its
  error. A `.leep` that is not a folder counts as a working
  copy that cannot be read. Outside a working copy `undo` needs a ref.
- **Commands dispatched before the check.** `run_with` answers some
  commands before it discovers the working copy. On a mismatch:
  - `auth agent` refuses: it makes a token on the server with the token in
    use, which may be the working copy's. `auth login` goes through, with
    the warning: it sends only the token it is given or gets from the
    browser login, to the server it names, and keeps it for that server
    alone. `auth status`, `auth token` and `auth logout` warn.
  - `upgrade` is not checked and does not warn. It downloads from the
    release site, and only a release on the server's own origin gets the
    server's token; that it may then send the working copy's
    `config.json` token to `LEEP_SERVER`'s origin is open (below).
  - `private`, `keygen`, `completions`, `env` and `cache` touch only local
    files; `init` and `clone` make a new working copy and record the
    server they were given; `config` asks a server only for `config
    server URL`, the address it is given. None is checked.
- **Never shown with credentials.** Both addresses go through
  `redact::url` in the refusal, the warning and `whoami`.
- **Moving a working copy is explicit.** `leep config server URL` records
  a new address, under the working copy lock. It refuses when the working
  copy has no base, and unless the new address answers for the base with
  that changeset (the answer's id and the changeset's own hash both equal
  the base), so it cannot point a checkout at an unrelated server; a
  hostile one that knows the base is not caught. The probe sends
  `--token` (typed for this address; used, never stored), `LEEP_TOKEN`,
  or the login stored for the new address. It never sends the token in
  `config.json` or the agent environment's token file, both meant for the
  old address. When either keeps a token, a note says later commands will
  send it to the new address. `LEEP_EXTRA_HEADERS` go with the probe, as
  with every request, so a mistyped address receives them. Nothing the
  address chooses is shown or kept (`Client::probe_changeset`): a failure
  is described in the client's own words (the HTTP status, no answer, the
  host of a redirect elsewhere, or not a Leep answer for this base),
  never with the answer's text, which could echo a credential in a form
  no masking catches; and the answer's version and features headers are
  not read, so nothing from them reaches the version note or
  `version-check.json`. Linked workspaces keep the old
  address, and the command says how many. `--global` and `--unset` are
  refused.
- **`whoami`** shows the recorded server and whether `LEEP_SERVER`
  differs (`local.recorded_server`, `local.server_mismatch`).
- **Workspaces** record the origin's server, not the one in effect, and
  `workspace add` and `remove` refuse on a mismatch. `workspace add
  --server URL` for another server than the origin's is refused before
  anything is made: the folder would record the origin's server, where a
  branch made with `-c` on the other server does not exist.
- **The e2e harness** strips `LEEP_TOKEN` and `LEEP_EXTRA_HEADERS` from the
  commands it runs, as it already did `LEEP_SERVER`, so a developer's
  environment cannot send their token to a test server.

## Open until commit 2
The token is still picked without regard to the server it goes to.
`LEEP_TOKEN`, `LEEP_EXTRA_HEADERS`, the agent environment's token file and
a working copy's `config.json` token are sent to whichever server the
command uses: with `--server` another address, after `leep config
server`, or in a read that warned. `LEEP_EXTRA_HEADERS` also go with
`config server`'s probe to the address typed. `upgrade` can send the
`config.json` token with a download from `LEEP_SERVER`'s origin. Commit 2
would send a working copy's tokens only to its recorded server, and is a
change to token handling: it waits for the maintainer's agreement, and
this ADR stays Proposed until then.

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
