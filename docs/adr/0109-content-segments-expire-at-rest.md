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
  first rule only, and no keyframe or directory filter expires: sections 2
  and 3 are off too).

The age is counted in memory (`FamilyState`), from the first pass of this
process that saw the segment over the floor; a pass that finds it under the
floor stops the clock, and a pass without a current walk (the ref log moved
since the live set was walked) neither starts nor stops it. A restarted
server starts the clocks again, and so does a process whose last pass of
the family ended over about two pass intervals before this one (logged,
and counted as `leep_derived_segment_age_clock_resets_total`)
(`failing_gap`, as for failing segments: the lease was with another
server, or no pass ran), so a clock only ever spans passes of one process
that saw the same thing throughout: an expiry comes later, never sooner.
A server restarted daily therefore never expires by age with the default
age; a rolling upgrade gets a whole age before the new binary removes
anything by it. The live set is walked again hourly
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
has run for `--derived-segments-expire-after` (a day; with `off` no
keyframe expires and the clocks are dropped), and that has no row, is checked against every patch row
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
keyframe clock: an expiry is postponed, never brought forward. The clocks
restart as section 1's do (a restart, a gap between this process's
passes). The age is not clamped to a minimum: liveness comes from the
search window (14 days and the skew), so the age only paces, and a
keyframe dropped under a derivation still patching on it costs that
derivation again, never a wrong answer; a server warns when it is set
under 5 minutes. Keyframes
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

1. lists the dead filters: the dead keys of every live segment's column
   3 first (a segment whose index is not loaded postpones the round to
   the next pass, before any row is listed; one that cannot be read or
   holds a column this binary does not know pins its keys), then the
   `tree-trigrams-v2` rows retention no longer keeps. Which segments a
   round rewrites (`filter_expiry::choose`): step 3's plan with every
   readable segment rewritten says what each would give back. A segment
   is worth rewriting for at least section 1's floor (64 KiB and 5% of its
   data blob). The most giving first, each is taken together with every
   segment holding its filters elsewhere or their dead ancestors, so the
   set taken is closed upwards and what ranked it still goes (a segment
   under its floor holding a dead parent of a worthy one goes with it: it
   blocks a floor's worth below it); groups are taken up to
   `content_filter_round_bytes` (16 MiB), the first whatever its size.
   Every other segment pins its dead filters (so they, and everything
   below them, wait), and one the final plan would rewrite for nothing is
   dropped. A segment left under its floor whose dead filters have dead
   filters below them (rows, or values the group rule did not reach)
   counts completed rounds in a row; at 7 (`FLOOR_PIN_ROUNDS`) it is worth
   rewriting for anything it gives back, so no dead subtree is pinned for
   good. Completed rounds are at least `expire-after` apart, so that is at
   least seven ages (about a week by default), and costs each such segment
   at most one rewrite in that time. The counts change only when a round
   completes: a round ended early adds nothing, and an overdue segment it
   chose stays overdue for the next try. They live in memory: a restart,
   or a merge or another server's rewrite replacing the segment (a new
   index), starts them again, so a server restarted more often than seven
   ages never reaches the override, and such a subtree waits until the
   segment is merged or meets its floor. A segment under its floor holding
   nothing with dead filters below is never rewritten for them;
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
   the round. A round ended before it stored anything is tried again a
   jittered quarter to whole of `min(expire-after, 1h)` later, so lands
   that keep coming delay rounds by an hour, not a day. One that stored
   blobs (ended by a move, by the bound below, or by an error after a
   store) is tried again one to four hours later: sooner would store a
   round's bytes of orphans (up to 16 MiB, kept until `gc` collects them
   past its grace) every few minutes on a busy store; a day would stall
   expiry on one. A round whose first store is older than
   `content_filter_round_max` (1 hour) at a store or at the swap is
   abandoned (`slow`), so the swap never names a blob stored longer ago.
   The first group is taken whatever its size, and a round too big for
   the bound stores the same segments again at each try; so each `slow`
   round in a row doubles the wait (two to eight hours after the second,
   and so on) up to `expire-after`, and a completed round resets it,
   bounding those orphans to about a round's bytes per age (a warning is
   logged from the third). The first group is not capped: it is closed
   upwards, so a part of it would give back nothing, and a cap would stall
   the subtree for good. `gc` collects a blob its condemn found
   unreferenced and older than `--grace` once the fence passes; it reads
   the manifests once when condemn starts (`gc_view`, live segments are
   never condemned) and once more when collect starts, after the fence
   and the mark, not before each delete (a condemned blob a manifest names
   by then is rescued). So a blob stored at `t` and named by a swap before
   `t + 1h` is safe when `--grace` plus the fence exceed that hour: the
   fence is the margin for the swap's write and clock skew, but can be
   zero (`--unsafe-no-fence`), so `gc` warns when `--grace` is under two
   hours (24h by default). A round found due on a live set walked before
   the last ref move waits for a pass with a current walk (counted,
   `stale_walk`, apart from the aborted rounds).
6. reads the ref log once more after the swap (or after the last row
   delete when there is no swap). A move found at any check after the
   round removed something (rows or values) is counted
   (`leep_derived_segment_filter_late_ref_moves_total`) and logged: a head
   that appeared may lack what was removed until retention's backfill
   derives it (below). On a busy store it rises with the aborted rounds.

Deleting every dead row first and then every dead segment value is not
safe: a row-held child of a segment-held parent would go before its
parent. The rule above keeps such a child for the next round instead of
deleting it after the swap, since other processes see a segment value go
only when they refresh their view, and a row at once. The rows of filters
the swap removes go before the swap, not after it: until the swap their
segment values hold them, while a row left after it would stand over
children the swap took (one held by a segment only), and a crash between
the swap and the deletes would leave it so.

Cost: a group is rewritten only for a segment giving back at least 64 KiB
and 5% of it; the segments taken with it give back what they block; an
overdue segment is rewritten at most once per 7 rounds. A round rewrites
at most 16 MiB of segments past its first group, and rounds come at most
once per `expire-after` (a day) plus the retries above.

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
server are found by the daily full check (`FORCE_EVERY`). Old revisions
are repaired by the next round, which removes the parent that was stored
over them. While a binary older than this one holds the retention lease
(a rolling upgrade), its backfill asks about the current roots only, so a
current head missing a filter below its root is derived again only by a
search of it, or once a new binary holds the lease.

With `--derived-segments off` no pass does this; search retention deletes
the dead filters' rows the same way (`RetentionOptions::expire_filters`,
rows only, a segment written earlier pins its filters), re-reading the
refs before each batch so a head that appeared keeps its subtree. Two
moves between two batches (A to B to C) show only C: B, landed after the
walk and moved away before the next read, can lose filters as it can
lose blob rows on the same path; only a search of B reaches them, and
derives them. Removals by both at once (servers with mixed settings)
stay safe: each removes a filter only after its own parents went.

Metrics: `leep_derived_segment_filters_expired_total{family, place = row |
segment}`, `leep_derived_segment_filter_rounds_aborted_total{family,
reason = stale_walk | ref_moved | slow}`, `leep_derived_segment_filter_late_ref_moves_total{family}`,
`leep_search_retention_rows_total{kind = "tree-trigrams-v2",
outcome = "expired"}`, and `PassReport::filter_rows_expired` /
`filter_values_expired` / `filter_rounds_aborted` (of them
`filter_rounds_slow`) / `filter_stale_walks` / `filter_late_moves`.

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
  round's bytes, one segment in memory at a time) and, cut short by a
  moved ref, runs again within the hour (later if it had stored blobs);
  after an error, at the next pass.
- `verify` and `repair` judge a directory filter row that is a patch on
  a keyframe no longer stored by the search window (retention's default,
  14 days, walked once when the first such row is met): in it, the row is
  wrong (`verify` counts it mismatched, `repair` rewrites it whole);
  outside it, it is what keyframe expiry leaves behind and is left alone.
  Both count them (`stale_patches`). The window is retention's default,
  not a server's `--search-retention`: on a store run with a longer one a
  patch on a gone keyframe between 14 days and that retention is left
  alone (a search of such a tree reads no filter, which is slower, not
  wrong); with a shorter one, `repair` rewrites rows retention would
  delete anyway.
- Known follow-up: in `build` mode (no row deletes) a group still takes
  every segment holding a swap filter's dead ancestors, including ones
  whose copies would wait on a row that stays anyway, so a round may
  rewrite more than it needs to. It costs bytes, not correctness.
- Memory: a segment's measured values (section 1) take about 75 bytes per
  value (key, column, bytes, keyframe), kept per live `content-v1` segment
  for the process's life: about 1.2 MB for a full 16,384-key segment, so
  tens of MB on a store of a few hundred segments.
- A dead filter whose tree node is not stored is removed when its parents
  allow, but its children are not known, so one kept for a later round can
  stand over a child removed this round. Only a search of a revision whose
  tree is derived, not stored (a changeset never landed) can reach it, and
  pays a derivation, never a wrong answer; a land stores the tree before a
  ref names it, and the new head's nodes are all unchecked, so retention's
  backfill asks about every one of them and derives what is missing.

## Amendments

### Measured at rest (2026-12-12)
The land-driven corpus, rebuilt by `scripts/storage-aged.sh` (seeded
edits, a reconstruction; Git 6.247 MB after `repack -adf`, not 6.354),
aged in both orders, then `gc` and `VACUUM FULL`, with no `repack --full`:
1.922 to 1.944 times Git on Postgres over five runs, 1.862 to 1.869 on
SQLite (PERFORMANCE.md, "Aged storage at rest (ADR 0109)"). This replaces
ADR 0107's estimate of about 1.9 times; the target, at most twice Git, holds.
The `perf` job now fails a change that takes either order above it. Blob
GC is still run by hand (`gc`); the store measured is after one.
