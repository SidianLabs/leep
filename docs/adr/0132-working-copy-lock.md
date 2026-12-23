# 0132. One writing command at a time in a working copy
Status: Accepted
Date: 2026-12-23

## Context
The CLI locked only the shared object cache (`.lock`, held shared by every
command and exclusive by `leep cache prune`). Nothing stopped two `leep`
commands in one folder from running at once. Each reads `.leep/state.json`,
works, and saves its own result, so the last to save wins while the files
are what both wrote. Two `leep switch` runs to branches `b` and `c` started
together left the folder on `c` with `b`'s files still in it, reported as
new files. A `leep commit` run during a switch committed while the switch
was still writing. A `leep status` run while a checkout writes finds
`materializing` set and says the checkout was interrupted, telling the user
to run it again with `--force`. Agents sharing a folder, or one agent running
commands in parallel, hit all three.

## Decision
`.leep/lock` is an OS file lock (`std::fs::File::lock`: `flock` on Unix,
`LockFileEx` on Windows), so a killed process releases it and nothing is
left to clean up.

- Commands that write the working copy's files or `.leep` (checkout,
  switch, commit, amend, stash push/apply/pop/drop, restore, apply, resolve,
  reset, merge, rebase, cherry-pick, revert, land, sync, bisect, `config`
  set or unset in the working copy, `private on/off`, `session
  start/update/end`, `work start`, `env set/unset`) hold it exclusive.
- `status`, `diff` and `bisect log`, which only read, hold it shared: they
  never wait for each other, only for a writer, and never see a write half
  done. `diff` lets go before it starts a pager, which may stay open for
  hours.
- `bisect run` lets go while the user's command runs, since that command
  may run `leep` in the same folder; a child that waited and failed would
  have its exit code read as "bad". Afterwards it takes the lock again and
  compares `.leep/state.json`, `config.json` and `bisect.json` with what
  they were; if any changed, or the lock cannot be had, it stops without
  marking the changeset (exit 5). The child's own exit code means what it
  always did.
- Everything else (log, show, branch, tag, review, who, watch, ...) reads
  at most the base and takes no lock, so it never waits.
  `wc_lock::mode` is an exhaustive match, so a new command has to choose.

The lock is taken before the state is read, at the start of the command,
and held until it returns. A command waits up to `LEEP_LOCK_WAIT` seconds
(default 10; `0` fails at once), saying after a second that it is waiting,
then fails with the conflict exit code (5), marked retryable. It names the
holder (`leep switch, pid N`, from `.leep/lock.holder`, a separate file
because Windows keeps other processes from reading a locked one) only when
that holder provably holds the lock now: an exclusive holder also holds
`.leep/lock.pid-N` for exactly as long, so a waiter that cannot lock that
file knows N is alive and holding. A killed holder's files are left
unlocked, are never named, and are removed by the next exclusive holder; a
shared holder is never named. A brief
wait lets a `status` sit out a `commit`; failing after it tells an agent
stuck behind a long `land` why, instead of hanging.

Where locking does not work (a file system without it, a `.leep` that
cannot be written) the command runs unlocked, as before, like the cache
lock.

**Order.** The working copy lock comes before the cache lock: a command
takes it before its first use of the cache, and `leep cache prune`, which
holds the cache lock exclusive while it reads working copies' states, never
takes a working copy lock. Neither can wait for the other while holding the
lock the other needs.

`leep-mcp` never opens a working copy (it reads and writes through the
server and the shared cache only), so it takes no working copy lock.

## Consequences
- Two writing commands in one folder take turns; their results are the
  same as running them one after the other.
- A lock per command does not stop two agents from taking turns in one
  folder, each seeing the other's edits as its own. Separate working
  copies (`leep workspace add`) are the answer. As a guard, each command
  that holds the lock exclusive records its session key's SHA-256 and
  time in `.leep/last-session.json`; one from a different session within
  15 minutes prints a warning on stderr naming the other session by the
  first characters of its key only. It never refuses; a command without a
  session key neither warns nor records; `LEEP_SESSION_WARN=0` silences a
  command's own warning but still records its session, so the other agent
  hears of it. What the file says is untrusted: it is cut short and its
  control characters escaped before it is printed (`folder_session.rs`).
- Notices memory (`.leep/notices.json`) is still saved after the lock is
  released; it is one file written by rename, and the last writer wins.
- An older `leep` takes no lock, so mixing versions in one folder keeps
  the old behaviour.
