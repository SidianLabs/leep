# 0109. Content segments expire at rest
Status: Accepted
Date: 2026-12-12

Amends [0106](0106-search-rows-as-derived-segments.md) (section 3, which
values a `content-v1` merge leaves out and when a segment is rewritten
alone). Storage PR 8, stages 2 to 4.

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

## Consequences
- No persisted format changes: no new kind, column, segment, manifest or
  row encoding; a rewritten segment is an ordinary segment. Older binaries
  read every segment this one writes.
- A server whose clock for a segment restarts (a restart, a lease moving
  between servers) expires it up to `expire-after` later.
- Rewritten segments free their bytes only when `gc` runs (there is no
  server-run blob GC yet).
