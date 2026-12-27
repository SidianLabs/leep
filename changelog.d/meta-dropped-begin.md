### Answered writes are not lost after a dropped call (Postgres)
- **Fixed.** With a Postgres metadata store, a write could be answered and
  then lost. When a call was given up just as its transaction started
  (its client left, or its time ran out), its connection went back to the
  pool with that transaction open. Writes of a single statement later sent
  on the connection were answered but not stored: other connections did not
  see them, their rows stayed locked, and they were saved or dropped together
  with whatever used the connection next, or dropped when it closed. Those
  are above all changesets, **approvals and other reviews, check results and
  signatures**. Such a call now always ends its transaction, and a pooled
  connection is checked for an open one before it is used, in place of the
  ping it had before. SQLite and in-memory stores were not affected by this.
- **Fixed.** Taking or freeing the lock of the automatic changeset
  compaction, given up half way, could leave the lock on a pooled connection
  (Postgres), so that no server compacted until it closed.
- To see whether a Postgres store was affected:
  - Search the Postgres log and the server's for `there is already a
    transaction in progress` and `current transaction is aborted`.
  - Run `leep-server verify`. It reports `missing_changeset` for a lost one
    that a ref or another changeset needs, and `missing_blob` where GC
    deleted a blob because it could not see the changeset using it, which
    takes a transaction left open for longer than `gc --fence` (15 minutes).
  - Look at recent approvals, check results and signatures, and give again
    any that is missing: `verify` cannot notice those.

  Finding nothing does not prove that nothing was lost: a write that nothing
  refers to leaves no trace.
