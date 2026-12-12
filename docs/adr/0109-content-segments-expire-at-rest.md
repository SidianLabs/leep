# 0109. Content segments expire at rest
Status: Accepted
Date: 2026-12-12

Amends [0106](0106-search-rows-as-derived-segments.md) (section 3, which
values a `content-v1` merge leaves out and when a segment is rewritten
alone, and that merges keep every directory filter) and the 2026-12-11
amendment of [0102](0102-blob-trigram-patches-and-retention.md) (what
retention's backfill asks about). Storage PR 8, stages 2 to 4.

## Context
The storage target is at most twice Git at rest, in `retire` naming every
family, after `gc` and `VACUUM FULL`. On the land-driven corpus of ADR
0106 and 0107 (Leep's history imported to 89fb9ad, then 2,000 edits five
at a time, 400 heads, the warmer indexing each head; Postgres; Git 6.354
MB) the store measured 16.05 MB, 2.53 times Git, once the 14-day search
retention had lapsed for every head but the newest. The `content-v1`
segments held about 5.6 MB of it, where the rows retention still keeps
would take about 2.6 to 3.0 MB:

- A `content-v1` segment was rewritten alone once a third of its values
  (by count) were blob rows retention no longer keeps. Counting values,
  not bytes, and blob rows only (1,995 of 7,711 values, 26%), that rule
  never fired on the corpus, and a segment just under it kept its dead
  bytes for good.
- A merge kept every keyframe and every directory filter, live or not
  (ADR 0106 section 3): 668 keyframes, 3.94 MB of raw rows, and every
  directory filter of 400 heads.

## Decision

### 1. Dead bytes, and when a segment is rewritten alone
A `content-v1` segment's **dead values** are the values a merge would
leave out (section 2 and 3 say which; until then the blob rows retention
no longer keeps) and the values of a column `repair drop` cleared from its
mask. They are weighed in bytes of the data blob: each value's share of
its block's compressed bytes (its encoding's raw bytes times the block's
compression ratio), measured once per segment and process when the pass
first reads the segment whole (the read every process already makes of
each live segment, ADR 0105) or writes it, and kept in memory (a segment
never changes). The index alone cannot weigh them: a block of the
directory column mixes 64 KiB filters and patches of a few bytes.

A segment is rewritten alone, without its dead values (the rewrite ADR
0106 already made, under the same rules: blobs stored first, one manifest
compare-and-swap, the old blobs in `retired`, and keys left out only while
the walk that judged them is current):

- **at once** when its dead values take a third or more of its data blob;
- **by age** when they take at least 64 KiB and 5% of it and have done so
  at every pass that knew what is live for `--derived-segments-expire-after`
  (`LEEP_DERIVED_SEGMENTS_EXPIRE_AFTER`, default `1d`; `off` leaves the
  first rule only).

The age is counted in memory (`FamilyState`), from the first pass of this
process that saw the segment over the floor; a pass that finds it under the
floor stops the clock, and a pass without a current walk (the ref log moved
since the live set was walked) neither starts nor stops it. A restarted
server, or a lease that moved to another server, starts the clocks again:
an expiry comes later, never sooner. The live set is walked again hourly
when no ref moves (ADR 0106), so heads leaving the window on a quiet store
are noticed without a land.

Cost: each rewrite reclaims at least 5% of its segment (or a third), so by
the age rule a segment is rewritten at most about once per
`expire-after`, and a store at rest converges after one round. The
rewrites share the pass's time bound with the merges (`max_seal_time`,
then `more`), one segment in memory at a time.

Metrics: `leep_derived_segment_expiries_total{family, trigger = dead |
aged}` (segments rewritten alone) and the gauge
`leep_derived_segment_dead_bytes{family}` (the dead bytes the last pass
that knew what is live counted), and `PassReport::expired` /
`dead_bytes`.

### 2. Keyframes expire one delay after their last patch
A keyframe (`blob-trigrams-keyframe-v2`, `tree-trigrams-keyframe-v2`) is
read only through a patch that names it. The compactor keeps one while a
**stored patch** names it: a patch value of a live segment (read from the
segments' measured values, section 1, so no extra read) or a patch row of
the column's kind. A keyframe with a row of its own is kept too: in
`build` every keyframe keeps its row, which would only be sealed again.

At every pass that knows what is live, the compactor starts a clock in
memory for each sealed keyframe no live segment's patch names, and stops
it when one does. A keyframe whose clock started at an earlier pass and
has run for `--derived-segments-expire-after` (a day, also when the age
rule is `off`), and that has no row, is checked against every patch row
(listed and read in steps, only when such a keyframe exists); if none
names it, merges leave it out and it is a dead value to section 1's
rules. One found named by a row (its own, or a patch row) starts its
clock again, so the rows are read about once a day at most. The clocks
sample: a keyframe is dropped at least a day after the last pass that saw
a patch on it (in a segment, or as a row when its clock fell due), never
by the rewrite that left that patch out, and a derivation that
read a patch on it a moment before (and writes another, `Chain::On`, which
reuses a keyframe without writing it) has a day to store it. Keyframes
whose clock runs count toward section 1's floor, so a segment's age clock
runs beside theirs and the rewrite follows when they fall due; a segment
whose unnamed keyframes stay under the floor keeps them until more of it
dies. A segment whose values are not known (unreadable) stops every
keyframe clock: an expiry is postponed, never brought forward. Keyframes
are still sealed whenever they are rows (the seal never judges them).

A keyframe can still go while a patch on it is stored: a derivation that
held a patch's bytes for over a day, a patch written by a server that
read an old view. Such a patch reads as not stored, as since ADR 0106 for
a keyframe `repair drop` cleared: a search derives the row again, and a
compare never counts it equal. Retention's filter backfill (ADR 0102,
amended 2026-12-11) asked whether a root's filter key was present, which
counted such a patch as stored; it now counts a filter as stored only when
it is whole or its keyframe is stored, and derives it again otherwise.

### 3. Directory filters go root first
Merges keep every directory filter (ADR 0106 section 3) because a stored
filter must mean its whole subtree's filters are stored: the warmer's
derivation stops at one, and the bounded queries' admission
(`search_start_stored`) and `stale-ok` trust one. A reader that finds a
child missing under a stored parent still answers right (a search derives
the child's filter on demand), but under `--indexing lease` a bounded scan
that cannot see the subtree answers 503 `indexing` on every retry, so the
rule is kept, not merely hoped for.

Every directory above a dead one is dead (a live tree's subtree is live),
so dead filters can go parents first. Once per
`--derived-segments-expire-after` (and never with `off`), on a walk of the
live set that is still current, a `content-v1` pass:

1. lists the dead filters: the `tree-trigrams-v2` rows retention no
   longer keeps, and the dead keys of every live segment's column 3 (a
   segment whose index is not loaded skips the round; one that cannot be
   read or holds a column this binary does not know pins its keys);
2. reads their tree nodes (without filling the node cache) for the parent
   edges among them; a node not stored (collected, or a lazy tree only its
   changeset's root derives) has no known children, so it can outlive a
   child removed before it (see Consequences);
3. decides, parents before children, when each goes: a filter held by a
   row only goes with the row deletes when every parent does; one held by
   a segment (and maybe a row) goes with the swap when no parent is kept
   and every segment holding it can be rewritten; any other is kept, with
   everything below it, for a later round (its parents are gone by then);
4. reads the ref log again, then deletes the rows, by depth below the dead
   roots, parents first, asking the lease before each batch: every prefix
   of them is closed upwards, so a crash anywhere leaves the rule
   standing. Rows go only in mode `retire` past the family's store
   feature, as `retire` deletes them; otherwise a filter with a row is
   kept, and only its segment values (copies) go with the swap;
5. writes every segment holding a filter the swap removes again without
   it (one at a time, all its other values kept), stores the blobs, reads
   the ref log again, and replaces them all with one manifest swap. The
   ref log is read before every delete batch and every store; a move ends
   the round, and the next one waits a whole interval.

Deleting every dead row first and then every dead segment value is not
safe: a row-held child of a segment-held parent would go before its
parent. The rule above keeps such a child for the next round instead of
deleting it after the swap, since other processes see a segment value go
only when they refresh their view, and a row at once.

A ref that moves after the last read of the ref log (a revert to an old
revision), and a derivation racing the removals (a search of an old
revision, or the warmer of a head that just moved, storing a parent over a
child removed a moment later) can still leave a stored filter over missing
children, or a current head without filters. Retention's backfill is the
net for current heads (amends ADR 0102's amendment of 2026-12-11): once
this process removed filters, the next backfill forgets what it checked
and asks about every current node, the roots read whole (a patch on a
keyframe that is gone counts as missing, section 2) and the others by key
only, and derives a missing one with its subtree. Removals on another
server are found by the daily full check. Old revisions are repaired by
the next round, which removes the parent that was stored over them.

With `--derived-segments off` no pass does this; search retention deletes
the dead filters' rows the same way (`RetentionOptions::expire_filters`,
rows only, a segment written earlier pins its filters), re-reading the
refs before each batch so a head that appeared keeps its subtree. Removals
by both at once (servers with mixed settings) stay safe: each removes a
filter only after its own parents went.

Metrics: `leep_derived_segment_filters_expired_total{family, place = row |
segment}`, `leep_search_retention_rows_total{kind = "tree-trigrams-v2",
outcome = "expired"}`, and `PassReport::filter_rows_expired` /
`filter_values_expired`.

## Consequences
- No persisted format changes: no new kind, column, segment, manifest or
  row encoding; a rewritten segment is an ordinary segment. Older binaries
  read every segment this one writes.
- A server whose clock for a segment restarts (a restart, a lease moving
  between servers) expires it up to `expire-after` later.
- Rewritten segments free their bytes only when `gc` runs (there is no
  server-run blob GC yet).
- Partial work is not carried between passes: a filter round runs whole
  (its row deletes are bounded by the dead filters, its swap by the
  segments holding them, one in memory at a time) and, cut short by a
  moved ref or an error, runs again at the next pass.
- A dead filter whose tree node is not stored is removed when its parents
  allow, but its children are not known, so one kept for a later round can
  stand over a child removed this round. Only a search of a revision whose
  tree is derived, not stored (a changeset never landed) can reach it, and
  pays a derivation, never a wrong answer; a land stores the tree before a
  ref names it, and the new head's nodes are all unchecked, so retention's
  backfill asks about every one of them and derives what is missing.
