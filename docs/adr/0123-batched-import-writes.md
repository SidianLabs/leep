# 0123. Batched changeset writes for imports
Status: Accepted
Date: 2026-12-12

Builds on [0043](0043-staged-land-batches.md) (staged land batches).

## Context
`leep-git import` decodes commits and uploads their blobs ahead, in
parallel, but stores the changesets one at a time and in parent-first
order: each one is a full `create_changeset_with_rows`. That costs a
metadata transaction and a durable write of every tree node the commit
changes: a loose file and an fsync per node, several per commit. On a
4-vCPU box git/git (83,264 commits) imported in 6 min 58 s, about 200
commits a second, with one core busy and three idle. Linux's 1.4 million
commits would take about two hours at that rate.

A land batch already solves the same problem for replays: its writes stage
in memory (`Staging`), read their own writes back, and are stored with one
blob write wave and one metadata write before the ref moves.

## Decision

### 1. `Repo::write_batch`
A `WriteBatch` creates client changesets through a staged handle on the
repo. Each create runs the ordinary checks and derivation: parents stored
or staged in the batch, contents present with their declared sizes and not
condemned, the tree built, and the root tree, generation, skiplist,
last-merge and caller's rows computed, so a batched changeset is stored
exactly as a lone create stores it. Tree nodes, changesets and rows stay
in memory until `flush`.

### 2. The flush keeps a lone create's order
`flush` stores, in order:
1. The named contents' directories synced (ADR 0044). The contents were
   uploaded through the real stores, durable file by file; a staged
   create's own flush does nothing.
2. The contents checked against blob GC again, with one batched read of
   their condemnation rows: the staged check may be a batch old.
3. The batch's changesets, and their parents stored before it, rescued
   from changeset GC (ADR 0059), and those parents checked to be stored
   still. Staged handles skip the per-create rescue, as land replays do,
   so a sweep may have condemned or deleted one since it was staged.
4. The staged tree nodes, one pack when there are enough (ADR 0029).
5. The changesets with all their rows in one metadata write.

Stopping part way leaves only unreferenced objects, as an interrupted lone
create does. After a flush, or a failed one, the batch starts a new
staging, so nothing unstored is read back as stored.

### 3. The importer flushes every 512 commits
`leep-git import --batch-commits N` (default 512) flushes after N commits,
at the end, and before returning a decode or upload error, so a rerun
starts after what was stored. The git-to-Leep mapping rows go in their
changesets' write as before, so a mapping never names an unstored
changeset. `--batch-commits 1` stores each commit alone.

## Consequences
- Imports write one transaction and about one pack of tree nodes per
  batch instead of per commit.
- The importer holds the staged tree nodes of one batch in memory: a few
  directories a commit, megabytes for 512 commits of a wide tree.
- A crash loses at most one batch of work; the rerun imports it again to
  the same ids.
- The window between a content's GC check and its changeset being stored
  grows from one create to one batch; the flush's recheck closes it.
- Lands are unchanged.
- Measured on git/git (83,264 commits, 4 vCPU, local Postgres): 3 min 37 s
  with batches of 512 against 7 min 15 s one commit at a time, both ending
  on the same head; 168% CPU against 110%; peak memory 575 MB against
  349 MB; 7.8 GB of blobs against 8.5 GB.
- Measured again on git/git v1.7.0 (21,205 commits, 4 cores, local Postgres
  16, two runs each): 48 to 54 s against 114 to 115 s, peak memory about
  262 MB against 155 MB. Every changeset id, root tree, generation,
  skiplist, last-merge and git mapping row was the same from both.
- Batches publish more, smaller packs (1,018 against 789 for git/git). The
  file store keeps every pack open, so the importer and the server now
  raise their soft open-file limit to the hard limit at start
  (`leep_store::raise_open_file_limit`); without that the batched import
  failed with "Too many open files" at the usual soft limit of 1,024.
