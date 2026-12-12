# 0102. Blob trigram rows as patches on keyframes, and their retention
Status: Accepted; amended by [0106](0106-search-rows-as-derived-segments.md) and [0109](0109-content-segments-expire-at-rest.md)
(a row sealed into a derived segment while live outlives its window until
the segment is rewritten)
Date: 2026-11-14

Amends [0014](0014-code-search.md) (the blob rows) and
[0058](0058-one-indexer-per-kind.md) (a bounded search stores the blob rows it
computes). Follows [0094](0094-patched-directory-filters.md), whose rule it
applies to blob rows.

## Context
After ADR 0100 and 0101 a default server's blob store settles near Git's
size, and the database is what grows: 27.5 KB a land on Postgres over 400
CLI lands of corpus C (Leep's own history plus 40 edits each of five files
at depths 1 to 5 and 200 three-file edits), of which `blob-trigrams-v1` is
13.5 KB (49%). The maintainer's target is at most twice Git with indexes
on.

A `blob-trigrams-v1` row is the whole trigram set of one blob: 5.7 KB for
the average source file, 2 to 21 KB here. A land writes one for every file
it changes, though the set of the new version differs from the old one's by
a few dozen codes (15 bytes as a patch, measured on C), and the old row is
never deleted though no head holds the old version and searches rarely look
at it.

Two changes, from the storage plan's items M1 and Q5:

- store a new version's set as a patch on the previous version's, as ADR
  0094 does for directory filters;
- delete the rows of versions no head holds, after a grace period ("keep N
  days, then on demand"), since a row is a pure function of its blob.

## Decision

### 1. `blob-trigrams-v2`: patches on keyframes
A new kind **`blob-trigrams-v2`**, keyed by blob hash like v1, whose row is
one of three tags (bytes in FORMATS.md):

- **`0x00`** "not indexed" and **`0x01`** the whole set: the v1 encodings,
  byte for byte;
- **`0x02` patch**: `{keyframe blob, added codes, removed codes}`, the set
  of the keyframe (read from the new kind **`blob-trigrams-keyframe-v2`**,
  key = that blob) with the codes added and removed. A keyframe is always
  whole, so a probe costs at most two rows.

**The predecessor** of a file is the file at the same path in its
directory's predecessor: the directory ADR 0094 diffs a directory's filter
against (the same path in the first parent's tree, or in the nearest of the
next 8 first-parent ancestors whose tree has a filter). The derivation
already reads that directory's node with the level's nodes; the file
predecessors' rows are read in the same batched read as the files' own, so
a land's derivation makes no more round trips than before, and a keyframe
written by one land is in the filter cache for the next. Then, for an
indexed blob:

- predecessor's row a patch on keyframe `K`: a patch on `K` when it is
  shorter than the whole row and `patch² <= 128 × whole`;
- predecessor's row whole and indexed: that row becomes the predecessor's
  keyframe (the same set in its one encoding, so writing it is idempotent)
  and the blob a patch on it, under the same rule;
- otherwise, or when the rule refuses: a new keyframe (the whole row as its
  keyframe row and the empty patch on itself, 34 bytes) for a whole row of
  128 bytes or more, the whole row for a shorter one;
- no predecessor (a new path, a first revision, a search or a bounded
  query): the whole row.

The rule is ADR 0037's: a patch grows by `d` bytes a version, and the bytes
per version are least for a constant of `2d`. Replayed over the 3,858 file
versions of Leep's own history (whole commits, `d` in the hundreds) the best
constant is 256 (2.84 times smaller than whole rows; 128 gives 2.69); over
corpus C's 849 versions of small edits (`d` about 15) it is 32 (9.25 times;
128 gives 7.94). 128 is within 14% of the best on both, and a small file
(under 128 bytes whole) is never a keyframe, where the keyframe and the empty
patch would cost more than the row.

**Keyframes have a kind of their own,** for ADR 0094's reason: a
`blob-trigrams-v2` row depends on the predecessor's row when it was
derived, so two derivations racing on one blob from different predecessors
(the warmer and a search on another server) may write different, equally
correct rows, and the last write wins. A keyframe row holds only its blob's
whole set in its one encoding, so every write of it writes the same bytes;
it is written before the patch on it in the same ordered write, so a
derivation stopped anywhere leaves no patch without its keyframe; and it is
never deleted except by `repair drop --kind blob-trigrams-v2`. A patch whose
keyframe is not stored (a page-ordered drop racing a derivation) counts as a
row not stored: it is derived again, whole, and overwritten. A keyframe
that is there but not a whole set, or that the patch does not fit, is
corrupt, for `verify` to report.

**Reading.** A search reads a directory's blob rows in one batched read, as
before, and the keyframes of its patches through the search filter cache
(`--derive-cache-bytes`) in one more read when any is not cached; keyframes
the warmer writes are cached as they are written. The patch is applied at
the probed codes only, a merge of two short sorted lists against the
keyframe's codes. Answers are those of a search without the index, as
before.

**Checking.** `verify` and `repair` compare the set a row stands for with
the set recomputed from the blob, not the bytes; a keyframe must equal the
whole row byte for byte, and keyframes are checked first, so the patches on
a repaired keyframe are checked against it. A row that differs is rewritten
whole. A keyframe of a blob that is not indexed cannot be right and is
reported, not rewritten; the patches on it then fail their check and are
rewritten whole.

**Upgrade, online.** `blob-trigrams-v1` is retired but still read: a new
server reads a blob's v1 row wherever it has no v2 row, so the rows an old
server wrote keep answering and nothing is derived again. The fallback read
is skipped while the store holds no v1 row, which each process counts
(whether any exist is exact) at most every 10 minutes, so a store that has
none pays nothing. New servers write v2 rows only; old servers neither read
nor write them and derive v1 rows for the files of a head they find
without one, a few per land. Both versions keep sharing the search group's
index lease (`tree-trigrams-v2`), which is safe because the directory
filters they write are the same: whichever holds it warms heads in its own
blob format, and the other side reads or derives what it lacks. `repair
drop --kind blob-trigrams-v1` (or `upgrade-index --drop-retired
--old-servers-stopped`) deletes the old rows once no old server is left,
after copying every v1 row whose blob has no v2 row into
`blob-trigrams-v2` (the same bytes): a file unchanged since the upgrade has
only its v1 row and the filters above it stay, so nothing else would derive
it again.

**Rolling back** to a binary before this one: it reads only v1 rows, and its
warmer stops at a stored directory filter, so the files changed since the
upgrade have no row it reads. In `local` mode its searches derive and store
them on first probe; in `lease` mode its bounded searches store nothing, so
after rolling back such a fleet `repair drop --kind tree-trigrams-v2`
(with the old binary) makes its warmer derive the heads' filters again, and
every missing v1 row with them (OPERATIONS.md, "Upgrading").

### 2. Retention of blob rows
A task in `leep-server` (`search_retention`, `--search-retention`, default
`14d`, `off` to disable; `--search-retention-interval`, default `1h`, the
first pass 10 to 15 minutes after start) runs
`leep_derive::search::retention` under a store-wide lease (`maintenance` /
`search-retention`, held and renewed like the GC lease), so one server at a
time runs it, and in the index lane (ADR 0073), so it uses the index
connections and never the land path's. A pass:

1. **Backfills the current heads.** It walks the tree nodes of the current
   heads it has not checked yet (every node on a server's first pass, then
   what lands changed; a node is remembered once its whole subtree has rows,
   up to a million nodes), asks which of their blobs have neither a v2 nor a
   v1 row with the new `MetaStore::derived_present` (keys only), and
   derives up to 4,096 of them a pass.
2. **Finds the live blobs.** The heads are every ref's head now, and the old
   and new head of every ref log move within the window (newest first, read
   `--search-retention-skew` past the window's start, five minutes by
   default, so a server whose clock runs up to that far behind does not end
   a head's window early; the flag, hidden and for tests only before
   2026-12-11, also sets the `content-v1` seal's edge, ADR 0106, and is to
   be kept above the real clock skew between servers): every head a ref
   held at any time within it, deleted refs included. Their trees are walked
   iteratively, one batched read per level, each distinct node once, through
   a handle that never fills the shared node cache; heads whose changeset is
   gone are skipped. Liveness is a Bloom filter (10 bits a row of the kind,
   seven probes, about 1% false positives, each only keeping a row); the
   nodes walked are held exactly, since skipping a node would miss its
   blobs.
3. **Deletes the others.** The keys of `blob-trigrams-v2`, then of the
   retired `blob-trigrams-v1`, are listed 500 at a time with the new
   `MetaStore::list_derived_keys` (the primary key alone; the Postgres and
   SQLite backends never read a value), and the keys not live are deleted
   with one `delete_derived_keys` per batch. The pass rests three times as
   long as each batch took.
4. **Rereads the refs around each delete, when the ref log moved.** Before
   it, the blobs of any head not yet walked join the live set and leave the
   batch. After it, a deleted row whose blob a head that appeared meanwhile
   holds is derived again at once from the blob's bytes, tried three times;
   one that still fails stops the pass and is derived first at the next.

A pass is skipped when the ref log has not moved since the last pass, that
pass deleted nothing and its backfill finished, and it ran less than a day
ago.

Why it is safe beside lands, the warmer and searches, without coordinating
with them:

- A row a head holds is never left deleted by a completed pass: a head
  that existed before the check that precedes a delete is in the live set;
  one that appeared between that check and the delete is seen by the check
  after it, which derives the row again (a failure there is retried first
  by the next pass, and a restore lost with a restarted process is found
  by the next process's backfill); one that appeared after that check was
  warmed after the delete took effect, and a derivation computes every
  missing row of the directories it derives. A fault sweep
  (`fault_tests::retention_keeps_every_head_row_under_faults`) holds it
  with deletes applied then failed, failed restores, lost state and a
  racing land of old content.
- A head that takes over a whole directory unchanged from a revision older
  than the window (a revert to old content, a branch from an old commit, a
  rollback) reuses that directory's stored filter, so the warmer derives
  nothing below it. The next pass's backfill derives those rows; until it
  does, a search derives what it probes. ADR 0094's invariant, "a stored
  filter has its whole subtree stored", which the bounded checks and
  `stale-ok` rely on to judge cost, therefore holds for every current head
  once a pass has run, for every tree a head held within the window, and
  for older trees once searched. The answers never depend on it.
- So that such searches converge in `lease` mode, a bounded query now
  stores the blob rows it computes for the files it probes (with
  `put_derived_if_absent`, a pure function of the blob, safe to write from
  any server), not only in its own memory: a search over its budget stores
  what it computed, and the next attempt goes further. It still stores no
  directory filter and no keyframe. This amends ADR 0058's "a bounded query
  stores nothing".
- Keyframes are never deleted by retention: a live patch may stand on the
  keyframe of a blob no head holds. They are one per few dozen versions of a
  file (section 1); retiring the unreferenced ones needs each live patch's
  base, which a pass would have to read, and is left for later. Directory
  filters are not retired either (ADR 0094 left that open too).
- Searches of revisions inside the window are unaffected. A search of an
  older revision fetches each blob its query probes and lacks a row for, as
  after an import, once.

**14 days** keeps the revisions of the last two weekly cycles (open reviews,
the bases agents branch from, last week's release) as fast to search as
heads, while bounding the rows kept to two weeks of lands: at 1,000
one-file lands a day, about 14,000 patches of a few hundred bytes.

**Postgres frees space only after vacuum.** A deleted row is a dead tuple
until autovacuum marks its space reusable; later rows fill it, so `derived`
stops growing by what retention deletes rather than shrinking, and `VACUUM
FULL derived` or `pg_repack` returns it to the filesystem. Measured below.

## Consequences
- **Per land** (PERFORMANCE.md, "Blob trigram patches and retention";
  Postgres 16, 400 CLI lands of corpus C, one a second, every head warmed,
  against 31d8dff measured the same day):

  | Per land | Before | After |
  |---|---|---|
  | Database | 27.5 KB | 13.7 KB |
  | ... `derived` table | 23.8 KB | 9.9 KB |
  | ... blob rows and keyframes (key and value bytes) | 13.5 KB | 1.1 KB |
  | ... of which 200 one-file lands | 4.9 KB | 0.40 KB |
  | ... of which 200 three-file lands | 22.1 KB | 1.8 KB |

  Corpora A and B at rest are unchanged, as the storage plan expected: an
  import indexes only its head, all whole rows.
- With retention, a store's blob rows are those of the window's heads plus
  the patches of its lands; on a store older than the window the first pass
  deletes most of the kind. On corpus C, a pass after the window kept the
  head's 802 rows and deleted the other 612 (875 bytes a land) in 76 ms;
  on Postgres that left 612 dead tuples and the table's size unchanged
  until `VACUUM` made the space reusable, and `VACUUM FULL derived` gave
  back 434 KB of 9.87 MB. Patches leave retention little to reclaim per
  land; it bounds what a long-lived store keeps to the window's rows.
- Search latency (20 queries, two runs, a fresh server): unchanged on a hit
  (warm p50 9.3-10.0 ms against 9.4-10.2, round 1 p99 84-90 against
  88-102). A miss fetches each probed blob without a row: with every blob
  row of the head deleted, the first round's p99 rose to 287 ms while it
  stored 583 rows, and later rounds were warm. The ratio bench against
  31d8dff failed none of its 23 checks, one inconclusive (swarm sync p99,
  whose A runs differed 16x).
- A row of `blob-trigrams-v2` no longer has one value per blob: the same
  blob reached from different predecessors may be stored as different
  patches of the same set. Nothing depends on it, as with ADR 0094.
- A probe of a patch reads its keyframe, usually from the cache: one more
  batched read per directory on a cold process.
- Not done: retiring keyframes nothing live patches on, retiring the
  directory filters of trees no head holds, and an encoding or rule change,
  which needs `blob-trigrams-v3`.

## Amendments

### The backfill also derives missing directory filters (2026-12-11)
Retiring the directory filters of trees no head holds (above) needs a
safety net first: a current head whose filters are gone must get them back
without waiting for a search. On a server that warms the search index
(`--indexing local`, or `lease` with the search group among its
`--index-kinds`; warming on; `--warm-search`), the backfill
now asks, every pass, for the root of every current head (checked
before or not), whether their filters are stored (`derived_present`, keys only, segments
included) and derives a missing one as the warmer does (`tree_row_after`
the first parent's tree), which stores its subtree's missing filters and
rows. A stored filter means its whole subtree is stored, so only roots are
asked, and the children of a node whose derivation failed. A node is
remembered as checked only once its filter is stored too. Where no warmer
derives filters (`--indexing off`, warming off, `--warm-search false`,
or a `lease` server whose `--index-kinds` leave out search) a head is
expected to lack them, and the pass does not build them.

A row or filter the backfill cannot derive (a blob that cannot be read) no
longer stops the pass: it is counted (`backfill_failed`, and
`leep_search_retention_rows_total{outcome="failed"}` by kind), warned
about once a pass with the count and the first error, leaves the backfill
unfinished so the next pass runs and tries again, and the deletes go
ahead.

Filters can go while a head is not current, or with no ref moving at all
(`repair drop`, an expiry on another server), so remembering a node as
checked is not enough:
- Every pass asks about every current root's filter in one keys-only
  read, remembered or not, and a root whose filter is missing is checked
  again. A pass that would be skipped because nothing moved runs when one
  is missing. This brings back filters a drop that finished removed; a
  drop stopped part way can leave a root's filter over missing
  descendants, which a check of roots only does not notice, so the
  operator runs the drop again to the end.
- Below a root whose derivation failed, directories remembered as checked
  are asked again.
- What the backfill remembers is forgotten once a day (when a pass is
  forced anyway), so blob rows removed under stored filters are found too.

The rows filter derivations write count against `backfill_rows` (4,096)
with the blob rows: past it a derivation stops at its next write (leaving
whole subtrees stored, as a lost lease does) and the pass leaves the rest
to the next one, so one large head cannot hold the deletes up. The budget
is soft: it is asked before each write batch, and a batch let through
writes up to 1,024 rows, so a pass can overshoot it by one batch;
keyframe rows are not counted. An unfinished backfill goes on at about
4,096 rows a pass, one pass every `--search-retention-interval` (hourly):
a head of 100,000 rows with none stored takes about a day. Rows a refused
batch computed are dropped unwritten and computed again by the next pass,
never written twice. Every write the pass makes asks its lease first (the
backfill's own rows, the filter derivations' batches and the blob rows a
derivation stores on its own, and restores), and a lost lease stops the
pass instead of counting a failure for every directory below.

A node counted as having a filter when its key was present
(`derived_present`), so a root filter that is a patch on a keyframe since
deleted counted as stored, and the backfill did not derive it again.
Closed with keyframe expiry ([ADR 0109](0109-content-segments-expire-at-rest.md)):
a filter the backfill asks about counts as stored only when it is whole
or its keyframe is stored too; a patch on a missing keyframe is derived
again. In `--indexing
lease` mode the retention lease is not an index lease: the pass may run on
a server that does not hold the `search` lease, and derives as the warmer
would. A `repair drop` of search kinds therefore takes the retention lease
as well (ADR 0058, amendment of 2026-12-11).

### Every node is asked after an expiry at rest (2026-12-12)
Directory filters are removed at rest, root first ([ADR
0109](0109-content-segments-expire-at-rest.md)). A derivation racing that
can store a parent over a child removed a moment later, which a check of
roots only does not notice. Once this process removed filters (and daily,
as before) the backfill forgets the nodes it remembered as checked and
asks about every current node: the roots read (a patch whose keyframe is
gone counts as missing), the others by key only, in the batches the walk
already reads. A missing one is derived with its subtree. With
`--derived-segments off` the pass itself deletes the rows of directory
filters no head in the window holds, root first, once per
`--derived-segments-expire-after`.
