# 0127. Collect waits for open writes
Status: Proposed
Date: 2026-12-17

Nothing here is built. It would amend ADR 0012 ("Statement bound") and
ADR 0059 ("Fence").

## Context
A collect deletes what no stored changeset names, so before it marks, every
write that relied on "not condemned" must be visible to it. Today it gets
there by waiting long enough:

    fence > request timeout + statement timeout + clock skew

The request term covers the time between a request's fence read and the
moment it sends its write. The statement term covers the time between sending
a write and its commit.

The statement term does not hold. Postgres does not apply
`statement_timeout` to `COMMIT`, which can wait for a synchronous standby or
a slow disk. A commit that outlasts the fence becomes visible after the mark,
and collect deletes what it names. The same term is why `gc` must be given
the servers' `--meta-statement-timeout`.

Postgres knows which writes are open. Collect can ask instead of assuming.

## Proposal
Once the fence has passed, and before its mark, a collect waits until every
metadata write open at that moment has ended. This is the **drain**.

1. Take the lease and check the fence, as now.
2. List the transactions that hold, or wait for, a write lock on
   `changesets`, `derived`, `refs` or `ref_log`.
3. Ask again until none of those listed is left. Ones that started later do
   not matter: their requests read the fence state after the condemnation.
4. Mark, then go on as now.

The invariant becomes

    fence > request timeout + clock skew, then the drain

ADR 0059's has the same change: `statement timeout` goes from both of its
terms, and the flag TTL, the batch lifetime and the index fence stay.

**This does not free the fence of every timeout.** The request term stays,
because no database can see a request that has not sent its write yet. See
"Dropping the request term too".

### Why locks and not `pg_snapshot_xmin`
The first idea was to take a transaction id when the fence ends and wait for
`pg_snapshot_xmin(pg_current_snapshot())` to reach it. A transaction has no id
until it first changes a row, so that misses some writes. Tried on Postgres
16.16, each case with one open transaction:

| Open transaction | Should wait | `pg_snapshot_xmin` | `pg_locks` |
|---|---|---|---|
| `INSERT` waiting for a table lock | yes | **no** | yes |
| `INSERT ... SELECT` still reading | yes | **no** | yes |
| Inside `COMMIT`, past its `statement_timeout` | yes | yes | yes |
| Read only, such as a backup's snapshot | no | no | no |
| Writer in another database of the cluster | no | **yes** | no |

A write statement takes `RowExclusiveLock` on its table before it reads or
changes a row, and the transaction keeps it until its commit is visible to new
snapshots. `CREATE INDEX CONCURRENTLY` waits for writers on the same ground.

The query, with each transaction named by `virtualtransaction`, which is not
reused while the server runs:

```sql
SELECT virtualtransaction, pid FROM pg_locks
WHERE locktype = 'relation' AND mode = 'RowExclusiveLock'
  AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
  AND relation = ANY($1)
```

Waiting requests count (`granted = false`). `pg_locks` needs no privilege.
Collect must ask the primary: a standby does not list the primary's writers.

If `pg_snapshot_xmin` is used for anything later: compare it with
`pg_current_xact_id()`, not with `pg_snapshot_xmax`. The latter is one past
the newest *completed* id, so an open transaction can be equal to it and be
taken for finished.

### What it still misses
A write the server process has sent and Postgres has not started to read. It
holds no lock, and only the network bounds it. The skew allowance (one minute)
has to cover it, as it covers a server process that is paused between its
timer and its send. The statement term covered it only by being large.

### The other stores
- **SQLite.** Collect runs `BEGIN IMMEDIATE` and rolls back. SQLite has one
  writer at a time, so getting the lock means any write that held it has
  ended. A write still queued for the lock is not covered; the busy timeout
  bounds it and goes into the fence in place of the statement term.
- **Memory.** Nothing to wait for: each call changes the maps under a lock
  and has no await inside.

`MetaStore` gains one method, which answers *drained*, *still open* (with what
it waits for) or *unsupported*. The default is *unsupported*, and collect then
requires the statement term as today, so a new backend, or a wrapper that
forgets to forward the call, is slower and not unsafe.

### When a write does not end
Collect gives up after `--drain-timeout` (proposed: 10 minutes). It has
deleted nothing, exits with a conflict, and names the process id and age of
what it waited for. The condemnations stay, so the next collect goes on from
them. It never ends another session's transaction.

## What it replaces
- The statement term in both invariants, and in `gc`'s refusal of a short
  fence.
- `gc`'s need to know `--meta-statement-timeout`. It still needs
  `--request-timeout`.
- The server's own `statement_timeout` stays. It frees connections and locks
  held by abandoned statements, and keeps a drain short.
- The default fence stays at 15 minutes at first. With the default timeouts
  about 7 would do (5 of request, one of skew, and the flag TTL). Shortening
  it is a change of its own, after the drain has run for a while.

It does not replace the wait of a collect that finds a delete an earlier run
left announced (`Leftovers`). For changesets, whose deletes are Postgres
transactions, the drain could do that job in seconds instead of a fence. For
blobs it cannot: a bucket or a disk has no list of open requests.

## Cost
- **To a collect:** one query when nothing is open. Otherwise it asks every
  100 ms, rising to once a second, until the longest write open at that
  moment ends. Estimated, not measured: milliseconds on a normal server. Once
  per collect, not per batch.
- **To the servers:** nothing on any request. The drain takes no table lock,
  so no writer queues behind it. Reading `pg_locks` holds the lock manager's
  partitions for a moment; the cost with 2,000 agents' connections has to be
  measured before this is accepted.

## Testing
All on the store contract or with the paused GC clock, unless said.

1. **The hole, first.** Postgres: a changeset that names a condemned blob is
   held inside `COMMIT` by a deferred trigger that sleeps past the fence. With
   today's collect the blob is lost. With the drain it is kept.
2. **The table above,** as five tests of the store method. The first,
   second and fifth rows are what a change to `pg_snapshot_xmin` would break.
3. **A later writer does not hold it.** A write that starts after the list is
   taken stays open; the drain returns.
4. **Giving up.** A write that never ends: conflict, nothing deleted, and the
   next collect completes after it ends.
5. **Unsupported.** A store without the method, and each wrapper: a fence
   that omits the statement term is refused.
6. **SQLite.** A second connection holds a write transaction across the
   fence.
7. **Faults.** The 300-seed sweeps with a fault that delays a write's effect
   past the fence. The memory store needs a fault hook for this, as it
   applies a write at once. Then the crash test.

## Alternatives
- **`pg_snapshot_xmin`.** Simpler, but see the table: it misses two kinds of
  open write, and a long writer in an unrelated database stops collects.
- **`pg_stat_activity`.** Sees transactions without an id. It cannot tell a
  backup from a writer, and hides other roles' rows without `pg_monitor`.
- **`LOCK TABLE ... IN SHARE MODE`.** Waits for exactly the right writers,
  but every new writer queues behind it for as long.
- **A longer fence.** No value is enough for a commit that waits on a standby.

### Dropping the request term too
Writes could carry what they relied on. Condemn raises a counter in one row;
each request remembers the value it read with its fence state; its write
transaction locks that row for share and fails if the counter moved. A write
that relied on an old answer then cannot commit, however late, and the fence
needs no timeout at all.

It puts a locked row read in every create and land, makes writes open across a
condemn fail and retry, and changes every backend's write path. It is the only
option here that closes the gap under "What it still misses". Worth a
measurement before choosing, not worth holding the drain for.

## Open questions
1. Is the request term acceptable, or should the counter be measured now?
2. Should the sweep's use of the drain in place of `Leftovers` be part of the
   first change? Proposed: no.
