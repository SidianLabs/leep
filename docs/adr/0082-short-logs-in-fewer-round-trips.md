# 0082. Short logs in fewer round trips
Status: Accepted
Date: 2026-11-03

## Context
Agents read far more than they write, and each read is a new `leep`
process. `leep log -n 100` took 17-20 ms end to end against a warm local
server where `git log -n 100` took 6 ms, and 35-55 ms against a server
that had just started. Measured on a 100,000-changeset linear history
(`leep-history-gen`, local Postgres 16, release builds), the time went:

- **The server repeated a cold walk on every request.** The ADR 0030
  read-ahead learns a window by doubling it along skiplists: 22 store calls
  in 7 dependent round trips for 100 entries, and the same again on every
  repeat, because it used only the generations the ancestry cache held,
  never the parents and root trees it also holds. 9-12 ms a request, 27-32
  Postgres transactions.
- **The CLI resolved first.** A log or show of a ref (`leep log main`,
  `leep show main~1`), and every log outside a working copy (the target
  ref), asked `/v1/resolve` and then the log: two requests a process.
- **`leep show <id>` asked again** for a changeset it had shown before,
  though the answer is a function of the id.
- Not the cause: authentication (one blake3 compare), HTTP, JSON encoding
  (0.2-0.3 ms), or connection reuse inside a process (one pooled client
  already).
- A server's first request also opens its Postgres connections; with a
  warm pool and a cold cache the walk still takes 7 rounds of 2-3 ms.

There was no way to see this from outside: the server's metrics aggregate,
and a single slow request did not say where its time went.

## Decision
1. **`Server-Timing`.** `GET /v1/log`, `/v1/changesets/{id}` and
   `/v1/resolve` answer with a `Server-Timing` header: `resolve`, `walk` or
   `fetch` and `encode` phases, and `db` (and `resolve-db`) with the time
   waited for metadata reads and, in `desc`, the store calls and round trips.
   `leep_derive::read_stats` counts them in a task-local scope that the
   read-ahead's spawned batches inherit. The header is for diagnosis; its
   names are not a contract.
2. **The read-ahead uses the ancestry cache.** What a batch reads (parents,
   generations, root trees, and the generations skiplists name) is kept in
   the ancestry cache, as single reads already were. When the walk asks for
   a changeset whose parents the cache holds, those parents are guessed at
   once, transitively within the window, so a stretch the server has walked
   or created before is asked for in one batch. A batch reads no root tree
   the cache holds and no skiplist of a changeset whose parents it holds. A
   walk starts its first batch from the start's cached generation, and on
   the last step its caller expects, does not read parents whose generation
   it already knows. The answer does not change (ADR 0030 point 3); a
   property test checks cold and warm walks against the serial walk on
   random histories with merges and missing rows.
3. **Revisions in the path.** `/v1/log/{id}` and `/v1/changesets/{id}` also
   take a revision as `/v1/resolve/{rev}` does (ref, tag, `~N`/`^N`), with
   `/` sent as `%2F`; a 64-hex id is used as before. The answer is the same
   body as by id plus `Leep-Resolved: <id>`; a log's later pages are asked
   for by that id, since a cursor belongs to the query on the id. The CLI
   sends the revision when it does not already hold the id; a 400 (a server
   from before this, which takes only ids) or 404 (a short id, a typo) falls
   back to resolving as before, with the same hints and errors.
4. **Changesets in the client cache.** `leep show` keeps what
   `GET /v1/changesets/{id}` answered in the machine-wide cache, under
   `changesets/` keyed by id, and checks on read that the changeset hashes to
   its id. Only display reads it: commands that need to know whether a server
   has a changeset still ask that server.

A generation-range query for a linear stretch (`last_merge-v1` says which
ancestors are first-parent) would answer a cold window in one statement, but
needs an index on generation the schema does not have; that is a persistent
format change, not made here.

## Consequences
- On the 100,000-changeset history, a repeated `log limit=100` takes 4.5-5.4
  ms on the server instead of 9.7-12.6 ms, in 1 store call instead of 22
  (3 Postgres transactions instead of 27-32), and `limit=10000` 0.13-0.19 s
  instead of 0.27-0.30 s. End to end, `leep log -n 100` takes 10-15 ms
  instead of 17-20 ms (`git log -n 100`: 6 ms) and `leep --json show <id>`
  of a changeset shown before 5 ms instead of 7 ms. Bodies are byte for byte
  those of the old server (`docs/PERFORMANCE.md`).
- A server's first log of a stretch is unchanged: 7 rounds, plus opening
  pool connections. Warming the pool at start is a separate change.
- The ancestry cache fills faster: a log of 10,000 entries puts 10,000
  entries in it. It is bounded (about 2 x 262,144 entries) and keeps only
  values of immutable rows, like before.
- `/v1` grows: two endpoints accept more inputs, one response header and the
  `Server-Timing` header are added. Nothing persisted changes. Old clients
  are unaffected; new clients against old servers pay one failed request per
  revision log, then work as before.

## Amendment 2026-12-28: path logs read ahead
A soak's `log` of one busy file (`path=src/m00/f001.rs&limit=10000`) took 3.5
to 3.8 s after 98,000 lands, and under load got no answer in 90 s. The walk was
the cost, not building the answer: each of the 1,967 changes (1,428 on the
store of 68,000 lands measured below) needed the index entry at the previous
change's parents, 4 to 6 single reads (the changeset, its generation, the
path's index nodes) one after another, 5,839 to 8,750 statements in all for
1,428 changes. The time follows the number of changes, not of lands: a file
with 24 changes took 0.1 s on the same store. Every bit of delay on a read is
paid thousands of times: with 1 ms more per database answer the same request
took 34 s. `Server-Timing` hid it, as index-node reads were not counted.
Numbers: `docs/PERFORMANCE.md`, "Path logs of busy files".

1. **Followers.** After 8 changes, if at least 4 round trips were waited for in
   them, a path log without un-indexed changesets cuts the first-parent chain
   below it with skiplists, as blame does, and follows the path from each cut
   at once: at most 64 stretches, one per 4 changes aimed for. A read ahead aims
   for 24 to 1,024 changes, at most 4 for each one walked since the walk last
   looked: 8 changes say little about the density below, and in a history of
   merges a larger start read two to three times what a log of 100 needed.
2. **How far down** follows from how often the path changed *since the last
   look*, not since the log began. A file quiet for a year may have been busy
   before, and an average over the whole walk then plans far too deep for
   thousands of changes. Two limits keep a wrong guess cheap:
   - The followers know the steps the walk holds: they pass through them
     without a read and prepare none twice. Right below a prepared step the
     held ones also count towards what is wanted, as such a gap is short.
   - One read ahead prepares at most twice its aim and 64 more, and a walk
     holds at most 4,096 steps.
3. **When to stop.** A walk whose rows are cached goes on alone, and so does one
   whose read ahead waited for fewer than 4 round trips or gave fewer than 8
   steps. It looks again after 8 more changes. Reading ahead would only add its
   own work there.
4. **Batches.** The followers run in the request's task and their reads (index
   rows, generations, changesets) are gathered into batched ones, one batch of
   index rows and one of changesets out at a time. A path log thus takes up to
   two connections of the metadata pool where it took one; the default 16
   `log_filtered` permits of 8 cores can ask for 32 of the pool's 16, and wait
   for each other then. Two batches of each at a time took a log alone 8 to
   17% less time on git/git, but nothing less with 16 clients asking at once,
   for up to four connections. A batch reads the rows it finds in derived segments
   in storage order and holds the segment and block it is at, so each is read
   once for it, also where the caches have no room for one.
5. **Whoever sends the batches may go away.** A read is dropped where another
   read it was joined with fails, or with a request that gave up. The duty to
   send is a value the reader holds: dropping it puts the batch it had out back
   into the queue and hands the queue to the next read that waits. Without that
   the reads behind it could wait until the request's time limit. Blame gathers
   its reads the same way.
6. **Changesets in memory.** A filter is tested by the follower, and a
   changeset it does not let through is dropped there, as a walk of single
   steps does. Those kept take at most 4 MiB of memory; past that a step is
   kept without its changeset, which the log reads with the others when it
   answers. What the 64 followers are just reading is not counted, about one
   changeset each.
7. **On the heap.** What a read ahead needs is allocated when one happens. As
   part of the log's own future it was held on the stack by every call above
   it, and a context pack, which asks for logs ten calls deep, ran out of a
   worker's 2 MiB in a debug build.
8. **The answer is the walk's.** A follower only prepares the step below a
   changeset, and drops one whose reads did not all succeed. The walk takes one
   changeset after another as before, uses a prepared step or reads it itself,
   so order, cursors and errors stay as they were. One error is met less often:
   if a stored `generation` row cannot be read, a walk of single steps ends with
   an error, while a log that read ahead can have that number from a skiplist
   and give the whole, right answer.
9. `Server-Timing` counts index-node reads, and a batch as one round trip.
10. **Only with a processor to spare.** Reading ahead saves waiting by having
    the server and the database work for one log at the same time. On a full
    server short logs beside it waited longer for that, on the store a soak left
    more than on others, where the whole was done sooner. Nobody who is served
    well should get slower, so the path logs, filtered logs, blames, line logs
    and searches running in the process are counted, and a log reads ahead only
    while they are at most half as many as the processors, or one where there is
    a single processor. It looks before each read ahead, and each follower
    before each step; one that finds the server full stops, and the walk goes on
    alone from the steps there are. The count does not see other requests, other
    processes, or a database on the same machine. It also counts a blame that
    has given its permit back and waits for memory (ADR 0065), which uses no
    processor: while such blames wait, logs may read as they did before although
    processors are free.

`log --follow` walks as before. Nothing persisted changes.
