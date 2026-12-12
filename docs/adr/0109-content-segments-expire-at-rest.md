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

## Consequences
- No persisted format changes: no new kind, column, segment, manifest or
  row encoding; a rewritten segment is an ordinary segment. Older binaries
  read every segment this one writes.
- A server whose clock for a segment restarts (a restart, a lease moving
  between servers) expires it up to `expire-after` later.
- Rewritten segments free their bytes only when `gc` runs (there is no
  server-run blob GC yet).
