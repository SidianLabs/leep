# 0107. Consolidating delta repack
Status: Accepted
Date: 2026-11-16

Amends [0100](0100-automatic-delta-repack.md) (section 3, how delta packs
merge; its follow-up on chain heads; its one-off `repack --full` after
upgrading) and restates
[0039](0039-incremental-repack-and-pack-backups.md) section 3 (packs are
self-contained) as a decision, with why thin packs were not taken. Storage
PR 7, stage 1.

## Context
A delta run of the automatic repack (ADR 0100) can only compress an object
against a base in the pack it writes: the walk names the previous version,
but when that version is in an older pack the store drops the hint and the
object is written whole (FORMATS.md, "Packs": the base is another entry of
the same pack). So the first new version at each path in each run is
whole. Nothing revisited those frames: a pack a delta run wrote is listed
in `packs/considered` and never wanted again, and the geometric folds and
tiered merges that later bring a head next to its base copy frames.

On edits that touch many different files (corpus B landed head by head,
400 heads with the warmer on), almost every edit is the first at its path
in its run. Measured on that corpus, the blob store held 24.25 MB where a
`repack --full` of the same store gives 12.80 MB: 1,674 file versions and
738 tree nodes were whole only because their base was in an older pack,
10.5 MB of the 14.2 MB the store was over its target, about 5.2 KB a
one-file edit, for good. ADR 0100's 2,192 bytes a land came from a corpus
that edits the same few files and does not hold for wide edits.

Thin packs (an index naming bases in other packs) would avoid the whole
frames, but they are a format change (a new index magic that old readers
refuse, a store feature and two releases, cross-pack chain reads with a cap
on packs touched, and GC, retirement, backup, sync and `verify` keeping a
tombstoned base while a live delta in another pack names it), and they gain
nothing at rest over compressing the frames later.

## Decision

### 1. Packs stay self-contained
A pack's deltas name bases in the same pack only, as ADR 0039 section 3
already says; retirement (ADR 0080), backups, GC and object stores rely on
it. The frames a delta run must store whole are compressed later, when
packs are consolidated, as `git gc` does.

### 2. Consolidation
At each check of the automatic repack, on a filesystem store, when no delta
run is due (nothing waits, or less than every threshold) or right after a
delta run that leaves no further batch (a busy store may never be below
every threshold), the background task judges its **delta packs** (every pack that is not a whole pack
waiting for a delta run) no larger than `--auto-repack-consolidate-max-bytes`,
smallest first, up to half the ceiling on bytes waiting for cleanup
(section 5). Let `L` be the largest of them. A consolidation is an incremental repack
that names exactly those packs (`RepackOptions::packs`; every other pack in
`leave`, no loose object), at the delta run's level, given the hints of a
walk:

- `wanted(h)`: `h` is stored whole in one of the packs other than `L`;
- `walk_through(h)`: `h` is loose, in a whole pack, or in one of those
  packs.

So the walk covers the history written since `L` and stops at changesets
whose root tree is in `L`; it never walks all of history. The repack takes
exactly the packs it names, checked under the repack lock
(`RepackOptions::fold_only`): a land pack written while the walk ran is not
folded in, where it would be copied whole, with no hints, into a pack
recorded as considered. A delta run names the delta packs of its own
listing the same way, for the same race. `L` is merged, so
the bases the walk names there are in the table. `write_order_redelta`
gives each whole frame the walk's base, and every delta frame is copied
(ADR 0100 section 2). The writer's chain cap holds where chains join: a
frame whose base is already 63 deltas deep is not copied but written
whole, so a joined chain stores one whole frame per 64. Tombstoned
objects are dropped, and frames whose base GC deleted are compressed
again, as in any merge.

### 2a. Trees that are not stored
Amended 2026-12-11. A lazy create's root tree (ADR 0069) is in no store,
so neither callback accepts it, and the walk used to stop there: at the
members of a fast-forwarded stack below its tip, and at heads set by a
plain ref update (git mirror imports, a working copy's unlanded commit).
On a busy store a consolidation then judged little or none of the history
below them. Now, only where the walk would stop, it asks whether the root
is stored at all (one read; none for a tree this process knows it left
unstored). If it is not stored, the walk goes through that changeset and
down the nodes a derivation from the nearest stored tree builds:

- The derived nodes are kept by the walk itself, not only in the bounded
  caches, which under many lazy heads evicted them before the walk read
  them, failing it with "not found". A head's derivation brings the nodes
  of the stack below it too, so each stack is derived once a walk. The
  derivation neither starts from nor fills the shared lazy-node cache, so
  a walk through many heads does not push out the nodes readers use. The
  nodes are capped at 256 MiB (counted as the node caches count, three
  times the encoding), a hard cap checked before a tree's nodes are added;
  a tree past it is not walked through, and no tree is derived after it.
  Without the cap they would scale only with the walked range, each
  distinct node once, but that range is unbounded for a full repack.
- A derived node is listed only if `wanted` accepts it (a materialized tip
  stores nodes a member below it shares). A node based on one that is not
  takes that node's own base instead, so a stack's tip is compressed
  against the stored tree below the stack.
- A root the walk cannot read (a corrupt node, a failed read) or derive
  ends the walk at that changeset, instead of failing every repack: the
  walk only orders the repack, which still packs what it misses, whole.
  A first parent's node the walk cannot read or finds missing is only
  lost as a base: for its child's objects, and for the child's node
  itself, which a repack (or the gain's measure) could not read it
  against either; the node takes the last node the walk met at its path
  instead, if that is another. One warning per walk counts them. Other
  read errors still fail the walk.
- A walk cut short any of these ways says so (`PackOrder::truncated`). The
  consolidation then remembers no figure for `L`, and a pack it writes
  from such a walk is not recorded as saving nothing, so its history is
  walked again. The walk's figures stand only for a back-off (a minute or
  the check interval, doubling per walk cut short in a row, up to 6
  hours, as after a failed walk), so a walk that stops early every time
  is not repeated over up to `walk_limit` changesets at every check. Such
  an under-count below the age rule's floor does not restart its clock.
- A walk stopped by `walk_limit` with a changeset it would have taken
  left says so apart (`PackOrder::limited`). It is logged and counted
  like a walk cut short, but its figures are remembered: they are exact
  for the `walk_limit` changesets it took, and a walk again from the same
  refs (depth first) takes the same ones. The server logs once per
  largest pack that whole frames past the limit stay whole until a
  `leep-server repack --full`.
  In one narrow case a walk stopped only by the limit can still read as
  truncated: with history past the limit, a lazy parent just past it
  whose sub-node has been evicted from both the lazy node cache and
  `node_origins` no longer derives, and is lost as a base. The walk then
  backs off as a walk cut short does, until a later walk does not meet
  that node; it is transient and bounded by the 6-hour back-off.

The cost a walk adds is one read per root where it would have stopped,
and one derivation per lazy head, which reads the stored directories on
the paths its chain changed.
The walk stays iterative and bounded by `walk_limit`, never walks all of
history, and `leep-derive` gains no backend dependency.

### 3. The largest pack's own frames, and upgrades
Frames whole inside `L` (left there by older tiered merges or geometric
folds, or by servers before this change) are judged once per pack and
process (again after a back-off if the walk was cut short), up to
`walk_limit` changesets back: the first judgement of a pack as `L` walks its history too (it is
then also `wanted` and `walk_through`), and records what its own frames
would save. While `L` stays the largest pack, later walks stop at it and
add that recorded figure. A consolidation that included `L` writes a pack
whose whole frames the walks all listed, recorded as saving nothing; a new
largest pack written otherwise (a large delta run, a geometric fold) is
walked once.

So an upgraded store needs no manual step: on the first start, once nothing
waits, the server walks its delta packs' history (within the size limit and
the 2,000,000-changeset walk limit) and compresses the heads earlier merges
left next to their bases, if the rules below say so. That replaces ADR
0100's "run `repack --full` once after upgrading" for delta packs within
the limit. The cost is one walk of that history per server start, on the
server's async runtime, like a delta run's walk (it reads metadata and
blobs), after the delta runs; measuring the sample and the rewrite run on
the background repack's thread at the lowest CPU priority. A store whose
whole frames cannot reach the rules' floor (section 4) is not walked at
all.

### 4. When it runs
The gain is what the consolidation would save:

- the bytes the walk finds, measured: the frames it lists that are stored
  whole and whose base is in the packs are counted by compressing an
  evenly spread sample of them (256 frames, at most 64 MiB, at the run's
  level) against their bases and scaling the saving to all of them. Not
  their stored size: a writer that had the base at hand already kept whole
  every frame a delta does not shrink (small tree nodes, rewritten files),
  and counting those would rewrite a clean pack on every start. Frames
  whose base is already 63 deltas deep are not counted either: the writer
  keeps them whole at the cap (every 64th version of a hot file); and
- the stored bytes of tombstoned objects in the packs, which the merge
  drops (dead derived-segment and GC-mark segment blobs, history the
  changeset sweep removed), which only `repack --full` dropped before.

It runs when the gain reaches `1 / --auto-repack-consolidate-ratio` (8) of
the bytes of the packs it rewrites, or when it is at least `1/64` of them
(and 64 KiB) and has waited `--auto-repack-consolidate-age` (24 h; `off`
leaves only the ratio). Waited means either that this process has seen the
gain above that floor for the age, or that the packs holding it are that
old: `L`'s file was written, and the oldest record of the other packs
(`PackDetail::oldest`, kept through merges) was written, at least the age
ago. The second survives restarts, so a server restarted more often than
the age (by upgrades, say) still applies the rule; a consolidation writes
a new `L`, so the rule rewrites the packs at most about once per age.
That clock is coarse: the oldest record of any of the other packs counts,
not of the frames that hold the gain, so an old small pack beside a fresh
gain can make the gain look older than it is. The bound still holds, since
`L` itself must be that old; a per-frame clock would need the write time
of every frame the walk lists, which the remembered figure does not keep.

A cheap filter skips the walk when the whole bytes of the packs (each
pack's `PackDetail::whole_bytes`, read once per pack) plus the tombstoned
bytes cannot reach the lower of the two floors. The task also remembers
what the last walk found outside `L`, and walks again only once the whole
bytes outside `L` have changed since that walk by an eighth of the ratio floor
(a 64th of the packs' bytes at the default ratio) or `L` changes. By
bytes, not by pack ids: a delta run's geometric fold moves judged frames
into a pack with a new id without adding any. Each walk
covers all the history since `L`, so walking after every delta run would
be quadratic in the bytes written between consolidations, and this way the
walks between two consolidations cost a bounded multiple of one. Until
then the remembered figure stands for the gain, which errs low by at most
those bytes. A consolidation that fails (a walk that meets an error, say)
is not tried again for a minute, or the check interval if longer, doubling
with each failure in a row up to 6 hours, so a walk that keeps failing is
not repeated over all of history every minute. New files never trigger a
rewrite: a first version has no base, so the walk finds no gain in it.

All the delta packs within the limit are rewritten, not only the recent
ones: the design's second option, merging the packs other than `L` when
their own gain passes the rules, was not taken, since right after each
delta run the newest pack's heads are a large share of the small packs and
that option would rewrite them at almost every check, quadratic in the
bytes written between consolidations of `L`. The ratio rule instead bounds
the work: the packs are rewritten once per eighth of their bytes in real
gain, a constant write amplification of a few times the bytes landed (the
geometric fold of ADR 0100 still bounds the pack count between
consolidations). The age rule makes the at-rest size reach the floor in a
day on a store that went quiet. For the same reason the tiered merges and
geometric folds of delta packs (ADR 0100 sections 1 and 3) are kept rather
than stopped: they copy frames, and a head one of them brings next to its
base is found by the next walk, or by the walk of a new largest pack
(section 3).

### 5. The size limits
Delta packs larger than `--auto-repack-consolidate-max-bytes` (2 GiB) are
never rewritten in the background, and one consolidation takes the delta
packs smallest first up to half the ceiling on bytes waiting for cleanup
(`max_pending_bytes`, 4 GiB, ADR 0100 section 5), so the largest packs
past that sum are left out too. Each pack left out is logged once per
process ("a delta pack is larger than ...") and left to `leep-server
repack --full`. The walks stop at their history, and bases in them are not
in the table, so frames whose base is there stay whole. A consolidation
holds the packs it replaced for the fence, so its cleanup stays within
half that ceiling, the exemption of section 6 included, and delta runs and
merges keep room beside it; and the rewrite (mostly copied frames, every
object decoded and checked) of at most 2 GiB takes minutes on one
low-priority core, not hours.

### 6. Disk during the fence
A consolidation may pass the cap on bytes waiting for cleanup (ADR 0100
section 5) when no cleanup but those of small merges (at most
`small_merge_bytes`, 64 MiB, with no loose copies) waits: a store that is
mostly one pack could never consolidate otherwise, and land packs keep
merging under load. When larger cleanups wait and its packs would take the
bytes waiting past the cap, it is held ("pending"), and delta runs wait for
it (`leep_repack_auto_skipped_total{reason="consolidation"}`) so no new
large cleanup starts: it usually runs within a fence. Delta runs wait two
fences at most from when it was first held, then one runs whether or not
it has (other cleanups may keep it held), so loose objects never wait long
behind it. That run re-arms the hold: the consolidation, held again by the
run's own cleanup, makes the next delta runs wait again, up to two more
fences, which that cleanup's fence fits in. Without the re-arm, a store
whose delta runs come more often than once a fence would keep one cleanup
of its own waiting at every check and never consolidate. Lands never
wait.

### 6a. Backup pools
A backup pool (ADR 0026, ADR 0039 section 6) keeps every object any
snapshot may need and deletes a pool pack the source merged away only once
other pool packs hold all its objects. A consolidation drops the objects GC
deleted, so the pool pack it supersedes always held one no other pack does,
and was kept whole: each consolidation followed by a backup added a full
copy of the rewritten packs (six rounds took a pool to six times the
source's pack bytes). So `sync_packs` into a pool now copies the objects
only such a pack holds (decoded from its stream, through any delta chain,
and checked against their hashes) into a new pool pack of whole frames,
publishes it, then deletes the old pack. Earlier such packs join the new
one while they are at most twice what it takes in, so they stay few. A
pool pack is rewritten only when that removes copies other packs hold, in
rescue packs of at most 256 MiB each (each is held in memory while it is
written); one with pool tombstones (written before issue #155) stays whole
as before. An interrupted run leaves both packs, and the next run deletes the
older. And since a consolidation can replace the source's packs at any
time, a backup whose pack copy outlasts the fence finds packs it listed
gone: it then lists the source's packs again (up to four listings) and
copies those that replaced them, instead of leaving their objects to the
loose copy.

Objects the source deleted are kept, not dropped: the pool does not know
which snapshots its operator keeps (retention is by deleting snapshot
directories, ADR 0026), and a retained snapshot's closure may name an
object the changeset sweep removed. Proving otherwise would mean walking
every snapshot's metadata at each backup. The pool therefore grows by the
deleted objects themselves, as a loose pool always did, and is reclaimed by
starting a new pool.

### 7. Whole frames of land and import packs are compressed again
A delta run (and `leep-server repack`) no longer copies a whole frame from
a whole pack it names, even when the frame stays whole (a first version):
land batches and imports write level-1 frames (ADR 0068), and the run
compresses them at its own level (9) instead. Frames of other packs are
copied as before.

### 8. Metrics
`leep_repack_consolidate_runs_total{outcome = ran | error | held}`,
`leep_repack_consolidate_gain_bytes_total` (the gain the walks expected of
the runs), `leep_repack_consolidate_seconds`, and the gauge
`leep_repack_whole_bytes_outside_largest` (whole bytes in the delta packs
other than the largest, at the last check). The log line "consolidated
delta packs" gives each run's packs, objects, whole frames, bytes before
and after, and the expected gain.

### 9. Unchanged
No persisted or wire format changes: no new file, index, frame, schema,
derived kind or API field, and hash types are untouched; a consolidated
pack is an ordinary pack, recorded in `packs/considered` like any delta
run's. Every object is decoded and checked against its address before it
is written, as in every repack. Crash safety is the publish sequence of
every repack (pack, rename, index, rename, retire, fence, delete), with
one rule made explicit: a cleanup deletes only the packs it replaced that
`packs/retired` still lists, read under the repack lock (filesystem and
object stores alike). A merge can reproduce a pack byte for byte, under
the same id, and a consolidation that rewrites one pack whose added
objects GC deleted inside the fence does exactly that: the pack an earlier
run's cleanup still means to delete is published again, and `retire_for`
(ADR 0080) takes it out of the record. Before, only the sweep honoured
that; the cleanup deleted by name, which would have removed the live copy.
It also deletes only packs whose recorded retirement is no later than its
own: one published again and then retired again by a later repack waits
for that later fence, which the sweep keeps. And a publish drops the
tombstones its pack's id carried before (its earlier copy's, which
`PackSet::tombstone` writes for retired packs too) before it adds the
deletes since its own read: the new copy holds only what was live when it
was read, so an object deleted then and uploaded again is live in it, and
an old line would hide it there once the pack that held the upload is
swept.
Old and new servers share a store; whichever holds `repack.lock`
decides, and an old server's merges only delay the gain. Object stores are
unchanged: they run a full repack on a schedule (ADR 0100 section 4), which
already compresses every head. Lands never wait for any of it.

## Consequences

- Measured on the land-driven corpus on Postgres (PERFORMANCE.md,
  "Consolidating delta repack"): all storage 15.61 MB, 2.46 times Git,
  instead of 26.92 MB (4.24 times). The history objects in the blob store
  end at 5.87 MB instead of 16.56 MB: the frames `repack --full` writes
  (6.07 MB), less 0.20 MB for first versions now compressed at level 9.
  The consolidations saved 99.4% of what their samples predicted (95 to
  110% each).
- On wide edits (storage size guard, a phase of 48 lands each editing the
  next file), blob bytes per land settle at 414 to 422 against 1,900
  without consolidation.
- What remains above 2x is not in packs: derived segments of the indexed
  heads (6.32 MB on that corpus, against 3.03 MB for the whole import) and
  the GC mark segment (0.59 MB). Inside the search retention window the
  corpus is at 2.46 times Git; if the content segments shrink to the
  import's size once retention lapses, about 1.9 times (an estimate).
  Which of the two "at rest" means is a maintainer decision.
- A consolidation rewrites the delta packs within the limit, decoding and
  checking every object: 0.19 to 0.75 s for 4.8 to 12.5 MB on the corpus,
  minutes at the 2 GiB limit, at the lowest CPU priority. The ratio
  rule bounds how often; the age rule can fire daily on a store that keeps
  gaining a little.
- A server start costs one walk of the largest pack's history, once
  nothing waits, unless that pack's whole frames cannot reach the floor.
- Stores over the limit keep their largest packs as they are and need a
  `leep-server repack --full` now and then, as before this change; a store
  that keeps growing past the limit gains one such pack per limit of
  compressed history.
- Follow-ups: derived and GC-mark segment blobs could stay loose instead
  of being packed (they are compressed already, never a base, and
  short-lived; GC would then delete their bytes at once), which is the
  second stage of storage PR 7, decided in
  [ADR 0108](0108-segment-blobs-stay-loose.md); and an incremental repack
  for object stores.

## Amendments

### Measured once retention lapses (2026-12-12)
The "about 1.9 times (an estimate)" above is measured: 1.922 to 1.944
times Git on Postgres, on a rebuilt land-driven corpus (Git 6.247 MB) in
both orders of retention and sealing, with the history packs at 0.93
times Git as this ADR leaves them (ADR 0109's amendment; PERFORMANCE.md,
"Aged storage at rest (ADR 0109)"). "At rest" means after retention has
lapsed, `gc` and `VACUUM FULL`, with no `repack --full`.
