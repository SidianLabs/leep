# 0151. SQLite writers take turns and share commits
Status: Accepted
Date: 2026-12-27

## Context
SQLite has one writer at a time. A connection that finds the write lock
taken sleeps and asks again, after 1 ms, 2 ms and up to 100 ms. Under many
small writes (each upload, create and land makes a few) the lock lay free
while its waiters slept, each holding one of the store's eight connections,
which readers then waited for. Inserts of a few rows took over a second, and
64 agents landing 20,000 changes got about 230 lands a second.

Every one of those writes was also a transaction with a sync of its own,
while most of them only store rows: their callers learn nothing but that the
rows are there.

## Decision
- **Turns.** Every write transaction of a process on one database file takes
  a fair in-process lock before it takes a connection, and keeps it until
  the commit: the store's, those of the session and identity stores on it,
  the compactor's, which has a store of its own, and the migration check of
  each store opened. Writers wait in order, without a connection. SQLite's
  own wait remains for other processes (`leep-server gc` beside a server).
- A writer waits for its turn at most 30 s, as long as SQLite waits for the
  lock, and then fails with the same error, so while another process keeps
  the lock, queued writers fail together, not one after another. The limit
  is on the turn alone: with it, a writer may wait another 30 s for a
  connection and 30 s for the lock.
- **Joined commits.** The plain upserts (`put_changeset`, `put_derived`,
  `put_derived_many`, `put_changeset_with_derived`,
  `put_changesets_with_derived`) queue, and the writes that waited together
  go into one transaction, up to 256 of them, about 2,048 rows or about
  4 MiB. A caller is answered only after the commit that holds its rows.
  There is no timer: a lone write commits at once, and a commit only gathers
  what arrived while the one before it ran.
- **No late writes.** A joined commit runs apart from its callers, so a
  request can end while it waits for a connection or the lock. Once it has
  the lock, it leaves out the writes whose callers are gone, on every try.
  GC's fence (ADR 0012) counts on this: a create that timed out must not
  store its changeset after a collect deleted the blobs it names.
- Everything that decides something (ref swaps, conditional rows, deletes,
  sessions, leases) keeps a transaction of its own.
- A write the database refuses must not fail the others: when a joined
  commit fails, each of its writes is made again alone and gets its own
  answer. When no transaction could begin in time, the writes that waited
  30 s fail and later ones wait on.
- In `leep-meta`'s unit tests every connection refuses a commit made while
  nobody holds the file's turn, so a new write that forgets to take one
  fails the first of them that makes it alone. Other crates' tests and
  release builds do not check.

## Consequences
- Durability is unchanged: `synchronous` stays `FULL`, and an answer still
  follows the sync of its commit. One call's rows are still in one commit,
  whole; they may share it with others'.
- 20,000 agents, each a small test program on the server's machine that
  lands one change, 64 at once, two malloc arenas, alternating runs. With 8
  CPUs: 89.9, 85.6 and 80.8 s before, 52.4, 49.4 and 49.4 s after. With the
  server held to the two threads of one core: 84.3, 87.9 and 88.0 s before,
  61.7, 61.3 and 60.6 s after.
- The compactor writes from a thread of the lowest priority and holds the
  turn while it does, so every writer may wait for that thread. With a pass
  every 2 s, where the default looks for work every 10 minutes, and the
  server on one core, six runs of 10,000 changes took 30.0 to 38.3 s, and 27.8
  to 39.7 s without the compactor; three runs before this change took 42.9
  to 47.8 s with it. Running its statements at normal priority made no
  difference that showed.
- A caller that goes away before its commit has the lock writes nothing.
  One that goes away after may find the rows stored, as on Postgres.
- A runtime that shuts down during a shared commit answers its writes with
  "the SQLite writer stopped", though the commit may still store them. That
  is safe because they are upserts: made again, they store the same rows.
- Reads never wait for a turn.
- `leep_meta_sqlite_joined_writes` counts the writes of each such commit.
