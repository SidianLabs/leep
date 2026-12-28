### SQLite keeps what it answered after a full disk
- **Fixed.** With a SQLite metadata store, the default, writes could be
  answered and then lost once a write had failed for want of disk space or
  on a disk error: **lands, changesets, approvals and other reviews, check
  results and signatures**. SQLite ends the transaction of such a write by
  itself, and the server went on using the connection as if it were still
  inside one. Later writes on it could be answered without being committed:
  other processes did not see them, and they were gone after a restart.
  Until then other writes waited 30 s and failed, also when there was room
  again. The server now closes such a connection at once, never begins a
  transaction inside another, and works again without a restart as soon as
  there is room. Earlier versions are all affected; Postgres and `mem://`
  stores are not. An in-memory SQLite store cannot replace its only
  connection, so after such an error it refuses transactions until a restart.

  To see whether a SQLite store was affected, search the server's log for
  `database or disk is full` or `disk I/O error`, followed by `attempted to
  call begin_with at non-zero transaction depth` or by `database is locked`
  that does not stop. The disk error alone, with the server running on after
  it, is reason enough to check; the other two make a loss nearly certain.
  What was answered between the error and the next restart may be missing:
  - Compare `leep reflog` with what clients were told landed, and land again
    what is missing. It shows moves of refs, not changesets.
  - Run `leep-server verify`. It reports `missing_changeset` for a lost one
    that a ref or another changeset needs.
  - Look at recent reviews, review requests, notes, check results and
    signatures: give again any that is missing, and check that each review
    shows its latest verdict. `verify` cannot notice those.

  Finding nothing does not prove that nothing was lost: a write that nothing
  refers to leaves no trace.

  Until a server is updated: after such an error, make room and restart it
  at once.
