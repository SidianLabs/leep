# Performance

Benchmarks live in `crates/leep-derive/benches/repo_ops.rs` (criterion). They
use `leep_core::memory` stores, so they measure Leep's algorithms and not a
database or object store. Real backends add per-call latency on top; what
matters here is how cost grows with repository size.

## Running

```sh
cargo bench -p leep-derive                      # default set, about 2 minutes
LEEP_BENCH_LARGE=1 cargo bench -p leep-derive   # adds 100k files / 100k changesets, about 4 minutes
cargo bench -p leep-derive -- land              # filter by name
cargo bench --no-run -p leep-derive             # compile only (what CI does)
```

Criterion builds with the release profile. Fixtures are built once per group.
Repositories use about 1000 files per leaf directory, nested three levels
deep (`a*/b*/c*/f<i>`). Large repositories are imported one directory per
changeset, so no single changeset parent is huge (see "Fixture note").

To record a baseline, run the large set on a quiet machine and update the
table below. Use `cargo bench -- --save-baseline <name>` and
`--baseline <name>` to compare a change against an earlier run locally. Delete
`target/criterion` afterwards if disk is tight.

## Results

Machine: 4 vCPU (`nproc` = 4), Intel Xeon @ 2.80GHz, 15 GB RAM, release
profile, in-memory stores. Median of 20 samples (10 for `log`).
Path-history rows (`cargo bench -p leep-derive -- 'log_path|last_change|derive_history'`) use a 10k-changeset linear history in which `d0/f` changes every 10th changeset and `rare/f` every 1000th; the `log` rows without a path (`-- log_10k_history`) use the same history and were measured before and after in one session on a shared 4 vCPU Xeon @ 2.10GHz, so compare them with each other rather than with the other rows. Numbers are
indicative; expect roughly +/-15% run to run.

| Benchmark | 1k | 10k | 100k |
|---|---|---|---|
| `create_changeset` (one file, files in repo) | 498 us | 457 us | 594 us |
| `land` fast-forward (files in repo) | | 3.1 us | 2.5 us |
| `land` replay, head moved by 1 (files in repo) | | 4.0 ms | n/a |
| `land` replay, head moved by 10 | | 3.1 ms | 3.7 ms |
| `land` replay, head moved by 100 | | 3.0 ms | 3.5 ms |
| `diff` one changed file (files in repo) | | 1.05 ms | 1.02 ms |
| `is_ancestor` root of tip (changesets) | 1.5 us | 1.6 us | 2.2 us |
| `merge_base` tip vs. branch from midpoint (changesets) | 5.0 us | 5.5 us | 6.7 us |
| `log` path filter, limit 10, old scan (10k changesets) | | 489 us | |
| `log` path filter, limit 10, path-history index | | 67 us | |
| `log` path filter, limit 1000, old scan (reads all 10k) | | 79 ms | |
| `log` path filter, limit 1000, path-history index (1000 matches) | | 9.3 ms | |
| `log` of a path changed 10 times, old scan | | 95 ms | |
| `log` of a path changed 10 times, path-history index | | 45 us | |
| `log` path filter, no match, old scan | | 75 ms | |
| `log` path filter, no match, path-history index | | 3.1 us | |
| `last_change` of a file, a rarely changed file, a directory | | 4.0 / 4.2 / 3.7 us | |
| derive the history index (per changeset, one file each) | | 32 us (36 us before the batched derivation of "Path history on Linux") | |
| `log` without a path, limit 100 (before / after ADR 0030) | | 95 us / 214 us | |
| `log` without a path, limit 10,000 (before / after ADR 0030) | | 22.7 ms / 59.7 ms | |
| `log` with an author filter matching nothing, all 10k (before / after ADR 0030) | | 8.6 ms / 35.5 ms | |

## Guarding performance in CI

ADR 0081. Two layers, both run on every pull request. Neither replaces the
benchmarks in this document: they catch changes of shape (more calls, more
at once, a collapse), not a 10% slowdown.

### Operation budgets

`crates/leep-derive/src/budget_tests.rs` runs each hot flow over memory
stores wrapped in `leep_testkit::budget::Budget`, on a new `Repo` (nothing
cached), and checks what it asked of the stores against `BUDGETS`:

```sh
cargo test -p leep-derive --lib budget_tests
```

The flows run on one thread, so the counts are exact and the same
everywhere. A failure prints which way and the full usage: calls, keys and
bytes per store method and per derived kind, and the most calls in flight
overall, per lane and per concurrent flow.

- **Over budget.** The change makes the flow do more storage work, or more
  of it at once. Find the method that grew in the usage. A call in flight
  holds a Postgres connection, so `meta in flight` is the connections the
  flow takes at once from its pool (`land lane in flight`: the four of the
  land pool). If the growth is intended, raise the line and say why in the
  commit.
- **More than 20% under budget.** Lower the line to the measured value, in
  the same change, so a later regression cannot spend the gain unseen.

Reapplying either half of #253's first version to this tree fails it: the
create read its skiplist beside its tree write (`create / meta in flight: 2
is over its budget of 1`, and 2 per create with eight at once), and the
skiplist plan started before the batch's own reads (`land batch / land lane
in flight: 5 is over its budget of 4`). The land-only bench gained from both.

### Ratio bench in CI

The `perf` job runs on pull requests and on each push to `main`. It builds
the base's `leep-server` and the change's on one runner (the base is a pull
request's merge base, or for a push to `main` the `main` it moved from: the
push's `before`, so the landings of one push are measured together, or
`HEAD^` when there is none or it is not in the clone) and runs `scripts/perf-ratio.sh`: a warm-up run of the base, then each server in turn, A B A B,
each on a fresh database, pinned to CPUs 0-1 with the generators on 2-3, under

- `leep-land-bench --agents 32 --duration 8 --files 2`, and
- `leep-swarm --agents 200 --think-ms 500 --duration 20 --ramp 5`, against
  `--meta-pool-size 8`, so 200 agents press the pool as 1,000 press 32.

`leep-perf-compare` then judges the four runs. The warm-up's readings are
shown in their own column and never judged: in 46 CI attempts on `main`
(19 to 23 December 2026) the first run had the largest p99 of the four in
124 of 228 readings, where chance gives 57, and the server's CPU time over
its land bench, which tracks the work it got done, was 0.93 of the
attempt's mean (median), down to 0.47.

| Kind | Checks | Fails when |
|---|---|---|
| Counts | lands not admitted, 409s, stalled agents, CAS losses, discarded pipelined attempts, reads shed by the servers | both B runs exceed `factor x max(A) + slack` (2x and a small slack) |
| Work per land | statements per land (all 1.15, land pool 1.3) from `leep_meta_statements_total`, write bytes (1.1) and database bytes (1.15) per land, batch mean (2x) | mean(B) / mean(A) above the limit |
| Throughput | lands/s, land bench and swarm | mean(B) / mean(A) below 0.7 |
| p99 | land bench land and create; swarm land, create and sync | both B runs above 1.5 x the slower A run; then, after one more pair (below), all three B runs above 1.5 x the slowest of the three A runs |
| Shown only | most connections in use, land and data pool | never; marked "report only (not judged)" |

A count or ratio check whose two A runs differ by as much as it allows is
reported inconclusive and does not fail: the runner was too noisy to tell.
The p99 rule has no such gate, since the slower A run already takes a
noisy pair in. Instead, a p99 alarm is measured again: when the only failed
checks of the first two pairs are p99s, `leep-perf-compare` exits 3 and
marks them "alarm: measuring a third pair", and `scripts/perf-ratio.sh`
runs one more A and B (a3, b3, about 80 s) and calls it again with
`--extra-a` and `--extra-b`. That pass judges only the alarmed checks, over
all three pairs, by the same rule; every other check keeps its first
verdict, so a failed count or work check fails at once and a passed check
cannot fail later. An alarm the third pair does not confirm passes,
marked "alarm not confirmed by a third pair", with a GitHub warning
annotation naming the check: several of those in a row on one check are
worth a look. A value missing from the third pair fails, and the script
runs at most one extra pair (ADR 0081, amendment of 2026-12-27). A value that no A run reports (statements, before ADR 0081)
is skipped, and the totals name it and leave it out of the judged checks.
A swarm or land-bench run whose `--metrics` pages could not be read
writes `metrics_unread: true` and null counts; such a run, A or B, fails
the comparison at once with a line naming it, before any check is judged,
so a failed scrape is never taken for a server without the metric.
A value that some runs of one side report and others do not, or that A
reports and B does not, fails, as does a results file with no rows and
lands/s of zero on the B side. `scripts/perf-ratio.sh` stops with an error
when a server exits during its load, the warm-up included. The table goes
to the job summary.

**What the limits catch, and what they miss.** These numbers come from the
46 attempts above. None of them held a real slowdown: the 4 that failed
under the earlier rules were noise (two passed on a rerun, and the A side
of the run after 0d9a8efb measured its code at the usual p99). So what is
caught is simulated by scaling the B readings. Under the earlier rules
(p99 mean(B) / mean(A) above 2x with an A/A gate; pool peaks as counts)
3 of the 46 attempts failed on a p99 and 1 on a pool peak. Under these, 1
fails: 2b06beeb, a change to the CLI only, whose swarm sync p99 was 4.6
and 10.2 ms on A and 66.6 and 120.2 ms on B, in an attempt whose swarm
land p99 also ranged from 105 to 435 ms. The earlier rules called it
inconclusive. The 1.5 was chosen on the same 46 attempts it is measured
on, so the false-alarm rate on new runs is probably somewhat higher than
1 in 46.

- p99: a uniform 2x slowdown of B fails some p99 check in 35 of the 46
  attempts, 3x in 44, 1.5x in 13. A slowdown that only reaches the tail of
  one operation, or only shows under more contention than 200 agents for
  20 s, is caught less often or not at all. Every p99 alarm in the 46 but
  2b06beeb's was a single outlying B run, which this rule passes. The factor stays 1.5
  until about 30 runs with the warm-up show how calm the A side has become.
- The third pair: a real slowdown whose third B run happens to be quick
  passes. The saved readings have only two pairs per attempt, so this is
  estimated by drawing six whole runs, with replacement, from the four runs
  of each of the nine attempts in `perf_compare_readings.rs` (one build per
  attempt) and slowing the B draws. With every p99 2x slower, 84% of draws
  fail where 93% did with two pairs; with only swarm sync p99 2x slower, 70%
  where 81% did; at 3x, 97% (99%) and 94% (96%). With no slowdown, 2% of
  draws fail where 7% did; four of the nine attempts were chosen as false
  alarms, so both are higher than on ordinary runs. Drawing from four runs
  understates how far a third pair can stray: take these as the size of
  the effect. On 27 December 2026 three attempts on `main` failed on one p99
  each on runners whose A runs alone differed 2 to 6x on that check; their
  readings are in the tests, and each passes with a calm third pair.
- Work per land: two figures, from the 46 attempts. The ratio the check
  judges, mean(B) / mean(A), reached at most 1.08x for statements per land
  (land bench 1.07x), 1.01x for write bytes and 1.04x for database bytes,
  and 1.22x for statements on the land pool (2dd29816), so that limit
  stays 1.3. Two single runs of one build (the two A runs, or the two B
  runs) differed more: by up to 1.24x for statements per land (land bench
  1.21x), 1.02x for write bytes, 1.11x for database bytes and 1.81x for
  land-pool statements, which is why the checks compare means. A change
  that adds about 15% to a land's statements, 10% to its write bytes or
  15% to its database bytes fails. A change that does more work on purpose
  fails too: say so, and by how much, in its description. The run on
  `main` stays red, and the next run compares against the change. There is
  no way yet to accept a rise in advance.
- Pool peaks catch nothing. A peak is the largest of about 25 one-second
  samples of a gauge capped by the pool (4 land and 8 data connections
  here). Between runs of one build it took every value from 1 to 4 (land)
  and 2 to 8 (data). As a count it would have caught a land pool pinned at
  its cap in only 6 of the 46 attempts, and it failed one with no change.
  The way to a real pool check is the share of samples at which the pool
  was full, taken from the same scrapes. Report it for about 30 runs, then
  set a limit from them.

46 attempts bound a false-alarm rate only roughly: 1 failure in 46 is
consistent with a rate of up to about 10% per attempt (95%, one-sided). They span
five days of pushes to `main` on GitHub's runners, and include no pull
request.

To run it locally against a branch's merge base, see the header of
`scripts/perf-ratio.sh`; give the same binaries twice for an A/A run.

**A/A on the dev box.** Two A/A runs of one release build (this change),
2026-11-03, Postgres 16 on the same 4-vCPU box with other agents building
beside it (load average 5 and 11 at the start). Every check passed in both;
the runs took 160 s and 165 s.

| | A/A 1: A runs | B runs | A/A 2: A runs | B runs |
|---|---|---|---|---|
| land-bench lands/s | 203.5, 213.3 | 215.0, 197.2 | 194.6, 284.8 | 198.7, 179.1 |
| land-bench statements per land | 10.6, 10.6 | 10.7, 10.5 | 10.6, 10.4 | 10.6, 10.7 |
| swarm statements per land | 28.1, 28.9 | 27.7, 26.5 | 28.2, 30.3 | 28.7, 28.3 |
| swarm write bytes per land | 1,754, 1,801 | 1,714, 1,759 | 1,731, 1,782 | 1,794, 1,798 |
| swarm lands/s | 33.1, 48.8 | 37.7, 31.0 | 42.3, 56.0 | 53.3, 54.1 |
| swarm create p99 ms | 293, 994 | 252, 252 | 3,146, 782 | 846, 769 |
| swarm lands not admitted | 36, 0 | 0, 44 | 0, 0 | 0, 0 |
| most land-pool connections in use | 4, 4 | 2, 4 | 2, 3 | 3, 4 |

Statements and bytes per land moved by 2-7% between runs of one build;
lands/s by up to 45% and create p99 by 4x, which is why wall time gates
only on collapses and noisy pairs read as inconclusive.

**What it does not catch.** The same day, B was a server with both halves
of #253's first version reapplied (the budget tests fail on it, above) and
A this change. Every check passed: statements per land 1.06x (land pool
1.20x), lands/s 0.96x and 1.04x, and the B runs' p99s were lower than A's
(noise). On a fresh store a few thousand changesets deep, with 200 agents
for 20 s, a create's skiplist is a few cached reads and the plan is
cheap, so neither half costs anything measurable; #253 regressed on a
500,000-deep store with 1,000 agents for 300 s. The ratio bench is for
collapses and for what only Postgres shows; the budgets are what catch a
change of shape.

## Rename detection

`cargo bench -p leep-derive --bench repo_ops -- detect_renames` times the pure
pairing of 1000 deleted and 1000 added files (ADR 0016), the default pair
limit's worst case. Contents are in memory, so blob reads are not included.
Same machine and profile as above, median of 10 samples.

| Benchmark | Time |
|---|---|
| exact: every added file is an unchanged deleted file | 0.5 ms |
| similar: every added file is an edit of one deleted file, about 30 lines each | 7 ms |
| shared: every file holds the same 200 lines and one of its own (200 million steps, the work limit) | 249 ms |

Exact detection is a hash map pass, so it stays linear however many files move.
Similarity scores line by line only the pairs that share a line, through an
index from line to added files; a pair sharing none scores 0 (100 for two
empty files) without it. Its cost is the fingerprints (linear in the
candidates' bytes), two sorts of their distinct lines, and one step per line
shared by a deleted and an added file. It stops at 1000 x 1000 pairs, 256 MiB
or 4 million distinct lines of candidates, or 200 million steps. The last two
were set by timing the worst diffs the limits allow with the same release
code on an 8-core 2.6 GHz Xeon VM, 1000 x 1000 files of 2,000 distinct lines
each (4 million lines):

| Lines | Bytes | Steps | Fingerprints | Pairing | Peak memory of the pairing |
|---|---|---|---|---|---|
| 8 bytes, unshared | 32 MB | 0 | 0.15 s | 0.27 s | about 150 MB |
| 8 bytes, 200 shared | 32 MB | 200 million | 0.15 s | 0.46 s | about 150 MB |
| 48 bytes, 200 shared | 192 MB | 200 million | 0.42 s | 0.47 s | about 150 MB |

Fingerprinting the full 256 MiB takes 0.57 s, so the worst diff within all
the limits takes about a second. The pairing looks at its stop flag between
its steps and before each deleted file; the longest stretch without a look
was 0.12 s in these diffs and 0.25 s with 1 deleted and 1,000,000 added
files, a shape whose setup (1.3 s), fingerprints (0.9 s) and pairing (0.7 s)
grow with the number of files rather than lines. A followed `log` pays
detection once per changeset that created the file, over that changeset's
own deleted and added files only.

On the server, at most 8 detections past the small ones are in progress at
once, and their steps share as many CPU permits as a quarter of the cores,
each step holding one only while it runs. A ninth detection waits for a
slot. A conflict report's search for renames
(500 ms for every read and the pairing) can spend its budget in that wait
while 8 large detections run: it then marks the conflicts
`rename_unsearched`, as it does when a search runs out of time.

## Squashes

`cargo bench -p leep-derive --bench repo_ops -- squash/` times a squash of a
review ref holding h changesets on a 1,000-file store: its create (the claim's
check and the `squash-held-v1` appends, ADR 0129) and its land onto a head
that moved, which makes a copy with the same rows. Each iteration starts with
no `squash-held-v1` rows. In-memory stores, so a swap costs no round trip;
the budget test `squash_budget` counts them: one batched read and one
batched compare-and-swap (`cas_derived_many`) per 256 held ids, in the
create and again in the land, so on Postgres 2 round trips more for a
squash of up to 256 changesets and 8 for one of 1,000 (about h / 4 before
the batched swap). The times below were measured with one swap per held id,
four at a time, before the batched swap.

| h | create, without / with the appends | land, without / with |
|---|---|---|
| 1 | 258 us / 262 us | 442 us / 427 us |
| 50 | 414 us / 446 us | 642 us / 720 us |
| 500 | 1.56 ms / 2.00 ms | 2.68 ms / 3.36 ms |

## Code search

`crates/leep-derive/benches/search.rs` compares an indexed search with a full
scan of the same revision (`use_index: false`, which also checks that both
return identical matches before timing). Same machine and profile as above.
`cargo bench -p leep-derive --bench search` takes about 5 minutes;
`LEEP_BENCH_SEARCH_FILES=4000` shrinks the repository.

Repository: 20 000 files (34.8 MiB) in 400 leaf directories of 50 files, each
directory drawing its identifiers from its own 300-word vocabulary, imported as
one changeset, in-memory stores. Median of 10 samples, limit 100 unless the
matches are fewer.

| Query | Matches | Indexed | Full scan | Speedup |
|---|---|---|---|---|
| word in no file | 0 | 7.2 ms | 86 ms | 12x |
| token in 3 files | 3 | 6.8 ms | 83 ms | 12x |
| word of one directory (100 matches, truncated) | 100 | 8.3 ms | 45 ms | 5x |
| same, ignore case | 100 | 9.4 ms | 57 ms | 6x |
| regex `word_[a-z]+\(\d+\)` | 44 | 17 ms | 102 ms | 6x |
| regex `(word\|quux_needle)` | 100 | 10.5 ms | 55 ms | 5x |
| common word in every file, limit 100 | 100 | 0.66 ms | 0.10 ms | 0.15x |
| regex whose trigrams are in every file, no match | 0 | 155 ms | 94 ms | 0.6x |
| regex with no required trigram | 0 | 92 ms | 91 ms | 1x (same path) |
| cold index derivation | | 1.0 s | | |

Index size for this repository: blob rows 36 MiB (1.9 KB per file, about 1.05x
the text, because the synthetic text is random letters), 521 tree rows 7.6 MiB
(all sparse). On source code the rows are about 30% of the text (measured on
this repository's own text files).

What the numbers say:

- A selective query reads only the files that can match: the 3-file token scans
  3 of 20 000 files (38 directories pruned, 147 files pruned by their sets). The
  remaining 7 ms is walking 521 directories (a tree node and a filter probe
  each) and probing the rows of the files in surviving directories. A scan of the
  same tree costs 83 ms of CPU here only because the data is in memory; against
  object storage the scan also pays one fetch per file, so the gap grows with
  fetch latency, while the indexed search pays for fetches only on candidates.
- The two cases where the index loses are the cost of consulting it when it
  cannot help. A common word with a small limit is slower (0.66 ms against
  0.10 ms; both are negligible) because the indexed path reads the root filter
  first. A query whose trigrams occur in every file reads a row for each of the
  20 000 files and then scans them all, 1.7x a plain scan. A later optimization
  could stop consulting rows once nothing has been pruned for a while.
- The walk is lazy: with enough matches it stops reading directories, which is
  why the "common word" case is sub-millisecond for both modes.
- Cold derivation is 1.0 s for this repository (20 000 blob rows and 521 tree
  rows, with 16 blob fetches in flight). It is paid once per distinct blob and
  directory, by the first search that needs it or by `leep-server derive-search`.

### Early stop and the directory filter cache

From [research/search-cost.md](research/search-cost.md), fixes 2 and 3.
Probing a row now stops once the requirement is false, and each `Repo`
caches the `tree-trigrams-v1` rows its searches read from the store (now
`tree-trigrams-v2` and its keyframes). Same
bench, indexed cases only, run one after another on the three commits on a
4-vCPU host that was also running another build (load 4 to 8), so
differences under about 15% are noise and the absolute numbers are slower
than the table above:

| Query | `main` | early stop | early stop + cache |
|---|---|---|---|
| word in no file | 12.8 ms | 6.9 ms | 5.2 ms |
| token in 3 files | 12.6 ms | 4.1 ms | 3.7 ms |
| word of one directory | 22.7 ms | 16.3 ms | 16.0 ms |
| same, ignore case | 25.1 ms | 21.1 ms | 18.6 ms |
| regex `word_[a-z]+\(\d+\)` | 30.6 ms | 21.2 ms | 24.3 ms |
| regex `(word\|quux_needle)` | 24.9 ms | 21.5 ms | 17.0 ms |
| common word in every file, limit 100 | 13.9 ms | 16.6 ms | 12.0 ms |
| regex whose trigrams are in every file | 570 ms | 633 ms | 478 ms |
| regex with no required trigram | 485 ms | 491 ms | 493 ms |

- Early stop helps most where most rows are ruled out: the 3-file token is
  3x faster and the absent word 2x. Where every row passes, nothing stops
  early and the times are within noise.
- In memory stores a cached filter saves only a pointer copy, so the cache
  barely shows in time here. What it saves is store reads, which the bench
  prints (index rows read by one search on a handle with cold caches, then
  by the same search again): absent word 72 then 1, 3-file token 199 then
  151, word of one directory 339 then 201, the unselective regex 20 522
  then 20 001. Every search on `main` pays the first number. The rows left
  are blob rows and the changeset's root tree. On Postgres the filters
  were 36.6 of the 45 MB a swarm search read.

### Directory filters as patches (ADR 0094)

`tree-trigrams-v1` wrote a whole filter, up to 64 KiB, for every directory
on a land's changed paths; `tree-trigrams-v2` writes a patch on a keyframe,
or one byte for a saturated filter. Postgres 16 on localhost
(`synchronous_commit=on`, `shared_buffers=1GB`), release builds of
`4c6d794` (v1) and of this change (v2), filesystem blobs, server defaults
(`--indexing local`, search warming on). Leep's own history imported
(`leep-git import --rev 4c6d794`: 221 commits, 738 files, 10.6 MB at the
head), then one land a second through the CLI (`leep commit` + `leep land`
on `main`, each appending one line to each named file), so the warmer
derived every head. A fresh database per version; sizes after the derived
table stopped changing, `pg_database_size` after a `CHECKPOINT`, and the
logical bytes of `derived` rows by kind.

| Batch | DB growth per land, v1 | v2 | Filter bytes per land, v1 | v2 (rows + keyframes) |
|---|---|---|---|---|
| 40 × `README.md` (depth 1) | 75,162 | 6,963 | 65,569 | 33 + 0 |
| 40 × `docs/ARCHITECTURE.md` (2) | 148,480 | 18,637 | 131,138 | 314 + 1,639 |
| 40 × `docs/adr/0014-code-search.md` (3) | 201,728 | 9,626 | 184,158 | 1,086 + 1,320 |
| 40 × `crates/leep-cli/src/main.rs` (4) | 248,627 | 10,854 | 234,243 | 1,920 + 4,200 |
| 40 × `crates/leep-derive/src/search/trigram.rs` (5) | 318,464 | 18,432 | 292,897 | 3,002 + 4,034 |
| **the 200 single-file lands** | **198,492** | **12,902** | **181,601** | **1,271 + 2,239** |
| **200 three-file lands** (`README.md`, `crates/leep-server/src/main.rs`, `crates/leep-derive/src/search/trigram.rs`) | **458,957** | **44,319** | **411,628** | **12,956 + 579** |

- Rows per land are unchanged (one per directory on the changed paths). At
  the end v2 held 4 dense, 97 sparse, 401 saturated and 1,600 patch rows
  (1.7 KB on average), and 10 keyframes (563 KB), most of them whole rows
  from the import's head promoted when a land first patched on them.
- The root and `crates/` are saturated: more than a quarter of their bits
  are set, so they cost one byte a version. The rows that were 30 to 53 KB
  sparse in v1 are now patches.
- What a v2 land still adds is mostly the new blob's `blob-trigrams-v1` row
  (4.7 KB a single-file land here, 21 KB for three files), the
  non-search kinds (about 1.5 KB) and Postgres's page and index overhead.
- Search, on the final head, 20 literal queries (rare and common tokens,
  one found nowhere), same matches and pruning in both versions except the
  absent token (v1 pruned at the root, v2, whose root is saturated, at its
  eight children):

| | v1 | v2 |
|---|---|---|
| warm, 10 rounds: p50 / p99 | 18.2 / 43.4 ms | 21.0 / 45.5 ms |
| server restarted before each query: p50 / p99 | 40.1 / 94.0 ms | 46.6 / 76.5 ms |
| bytes Postgres sent per search, restarted server (mean / max) | 2.50 / 3.62 MB | 2.46 / 3.57 MB |

  Latency differences are within the noise of the shared 4-core host
  (v1 and v2 ran at different times). Bytes were counted by a proxy
  between the server and Postgres. A warm
  search reads nothing from Postgres in either version. A cold one reads
  about as much: most of it is blob rows, and a revision's filters are no
  smaller to read, only to keep; a patch costs one more batched read for
  its keyframe when that is not cached.
- Only heads the warmer derives after their first parent are patched. A
  fleet that searches heads before they are warmed, on servers that do not
  hold the parent's tree, derives their rows whole, as v1 did.
- In the derivation tests, a land three directories deep still makes 11
  metadata calls (`search land` in the operation budgets), and a synthetic
  chain of 80 small lands into four directories under a dense root stores
  24x fewer filter bytes than whole rows
  (`patches_store_five_times_fewer_filter_bytes_than_whole_rows`).

### Blob trigram patches and retention (ADR 0102)

Measured with the storage plan's harness on Postgres 16, server defaults,
release builds of 31d8dff (before) and this change (after), the same day on
the same 4-vCPU host: corpus C (Leep's own history imported at 89fb9ad,
then 400 CLI lands one a second: 40 edits each of five files at depths 1
to 5, then 200 three-file edits), every head warmed; snapshots after the
store settles, `VACUUM` and `CHECKPOINT` first. Bytes per land:

| | 200 one-file lands | 200 three-file lands | All 400 |
|---|---|---|---|
| Database, before | 16,712 | 38,380 | 27,546 |
| Database, after | 11,756 | 15,647 | 13,701 |
| `derived` table, before | 10,609 | 37,028 | 23,818 |
| `derived` table, after | 5,571 | 14,254 | 9,912 |
| Blob rows and keyframes (key and value), before (`blob-trigrams-v1`) | 4,925 | 22,110 | 13,518 |
| Blob rows, after (`blob-trigrams-v2`) | 263 | 1,673 | 968 |
| Blob keyframes, after (`blob-trigrams-keyframe-v2`) | 132 | 136 | 134 |

The blob rows and keyframes shrink 12x for one-file and three-file lands alike, and
the rows fall under Postgres's TOAST threshold: `derived`'s TOAST grows 2.4
KB a land instead of 17.3 KB. What a land still adds is the directory
filters (3.7 KB of rows and 1.4 KB of keyframes, unchanged), the other
kinds (about 1.5 KB) and Postgres's per-row overhead. The blob store grows
the same (1,248 and 1,240 bytes a land, after the repack). Corpora A and B
at rest are unchanged (A 21.49 and 21.57 MB after the repack, B 30.28 and
30.36 MB, this harness): an import indexes only its head, whose rows are
all whole.

The keyframe constant was chosen by replaying the rule over real file
histories (`patch² <= k × whole`, keyframe rows charged 60 bytes of
overhead):

| `k` | Leep's history, 3,858 versions (whole commits) | Corpus C, 849 versions (small edits) |
|---|---|---|
| 16 | 1.87x smaller than whole rows | 9.08x |
| 32 | 2.15x | **9.25x** |
| 64 | 2.43x | 8.76x |
| **128** | 2.69x | 7.94x |
| 256 | **2.84x** | 7.25x |
| 512 | 2.82x | 6.47x |
| no keyframes after the first | 1.49x | 5.70x |

128 is within 14% of the best on both.

**Search latency** (20 queries, literal, limit 100, on the final head of
the stores above; a fresh server each run, round 1 cold, rounds 2 to 4
warm; two runs each, milliseconds):

| | Round 1 p50 / p99 | Warm p50 / p99 |
|---|---|---|
| Head, before | 12.0-12.1 / 87.5-101.6 | 9.4-10.2 / 24.2-24.4 |
| Head, after | 12.5-13.5 / 84.0-90.0 | 9.3-10.0 / 23.5-25.8 |
| Revision 200 lands back, before | 12.6-13.4 / 85.1-85.8 | 9.6-10.8 / 22.3-27.4 |
| Revision 200 lands back, after | 11.0-11.6 / 81.9-85.4 | 9.3-10.2 / 22.4-24.9 |
| The same, after a retention pass deleted its rows (3 rows derived again) | 11.2-11.6 / 81.9-91.9 | 9.3-10.1 / 24.6-26.7 |
| Head with every blob row deleted (583 rows derived again) | 12.4-14.2 / 286.7-288.5 | 9.6-11.5 / 26.5-37.8 |

Patches cost nothing measurable on a hit. A miss costs a blob fetch per
probed file without a row: on a revision 200 lands back only 3 of its files
differ from the head, and the 20 queries derived 3 rows; with every blob
row of the head deleted (a revert to content older than the window, at its
worst) the first broad query fetched hundreds of blobs (p99 287 ms) and
stored their rows, and later rounds were warm again.

**Ratio bench** (`scripts/perf-ratio.sh`, base 31d8dff, this host): 0 of 23
checks failed, 1 inconclusive (swarm sync p99, whose two A runs differ
16x); statements per land 0.89-1.09x, swarm write bytes per land 1.00x,
database bytes per land 1.05x (the A runs 7,098 and 7,562, the B runs
7,742 and 7,705; the bench's files are a few lines, whose rows are whole
under either kind).

**Retention** on the same corpus, with `--search-retention 1s
--search-retention-interval 30s` (so only the five minutes the pass allows
for clock skew keep superseded rows): each pass took 37 to 59 ms and deleted
14 to 26 rows, so over the 400 lands the blob rows grew 833 bytes a land
instead of 968, the rows of the last five minutes of lands still kept. A
pass once the window had passed walked one head, kept its 802 rows and
deleted the other 612 (350 KB of key and value bytes, 875 bytes a land)
in 76 ms. On Postgres the deletes left 612 dead tuples and did not shrink
`derived` (9.87 MB); `VACUUM` made the space reusable (n_dead_tup 0, the
same size), and `VACUUM FULL derived` returned 434 KB (9.50 MB). Later rows
fill the reusable space first, so on a server that runs passes the table
stops growing by what retention deletes rather than shrinking. With whole
`blob-trigrams-v1` rows the same passes would have deleted about 13.5 KB a
land; patches leave retention a few hundred bytes a land to reclaim, and
its value is bounding the rows a long-lived store keeps to the window's.

## Verify

`leep-server verify` (ADR 0025, `docs/OPERATIONS.md`) over a store of 10 000
changesets built by the ignored test `verify_ten_thousand_changesets`
(`cargo test --release -p leep-e2e --test verify -- --ignored --nocapture`):
two files changed per changeset across 40 x 25 x 60 directories and files,
a merge of two side branches every 200 changesets, SQLite metadata and a
filesystem blob store, with the path-history index, last-merge rows, the search
index for the tip and two blame rows already derived. 4 vCPU Intel Xeon
@ 2.10GHz, 15 GB RAM, a machine shared with other builds, release build.

| Mode | Time | Peak RSS |
|---|---|---|
| `verify` (sample of 256) | 7.0 s | 36 MiB |
| `verify --full` | 51 s | not measured |
| `verify --full --rehash` | 52 s (59 s on a busier run) | 104 MiB |

Reachability is the part that scales with history: every changeset is read
twice and every new tree node once. `--full` adds a recomputation of every
derived row, which costs about what deriving them did (the warm-up above took
44 s). The files here are small, so `--rehash` adds little; it is bound by
reading the blob store.

### A soak store, with lazily created trees

`leep-server verify --full --rehash` over a soak store of 13,148 changesets
(`leep-soak`, lazily created trees, Postgres metadata, a filesystem blob store,
search derived on its heads, 62 blame rows on the tips). 8 vCPUs, 8 GB RAM,
release build, run alone.

| Build | Time | Per changeset |
|---|---|---|
| before the history-order tree row pass | 1,805 s | 137 ms |
| history-order pass, every blame row recomputed | 509 s | 38.7 ms |
| the same, with the blame budget (30 s) | 332 s | 25.3 ms |

Where the 332 s went: history, trees and blobs 151 s; tree filter rows in
history order 117 s; blame 37 s (15 of 62 rows, about 2.5 s a row, the budget
stopping after the row that crosses 30 s); rows keyed by content 24 s; the
rest under 4 s. Recomputing a blame row walks the file's history, so its cost
grows with the history: `--blame-recompute all` paid 189 s here for 62 rows.

Memory grows with the history and is not bounded: about 2-3 MiB more per
10,000 changesets, the sets of rows and nodes compared. Peak RSS was not
measured.

**How it grows with the history** (2026-12-24). Two more soak stores, made
for this by `leep-soak` (50 agents, `--think 2s`, Postgres, release build)
and verified by its final step, on an 8 vCPU machine with 7 GB RAM,
run alone:

| Swarm | Changesets | `verify --full --rehash` | Per changeset |
|---|---|---|---|
| 3 minutes | 6,551 | 165 s | 25.2 ms |
| 9 minutes | 19,532 | 588 s | 30.1 ms |

Three times the changesets took 3.6 times as long: the time per changeset
grows with the store, by about 0.38 ms for each 1,000 changesets in it.
The soak's final-step limit is fitted to these two (`leep-soak`,
`final_limit.rs`): 22.75 ms a changeset plus 0.377 ms for each 1,000 in
the store, which gives 364 s for the 13,148 above, 10% over the 332 s
measured there. The verify of the 6,551-changeset store restored into
SQLite took 113 s; its final backup 12 s and restore 10 s; the last
invariant check, in the harness, 2 s at 6,551 and 10 s at 19,532.

## Backup and restore

`leep-server backup`, `backup-verify` and `restore` (ADR 0026,
`docs/OPERATIONS.md`) over a store of 5 000 changesets built by the ignored test
`backup_and_restore_timing` (`cargo test --release -p leep-e2e --test backup --
--ignored --nocapture`): a linear history, three small files changed per
changeset, 32 441 derived rows (the search index for the tip is warmed), 50 000
blobs and tree nodes (21.4 MiB) on a filesystem blob store, and a 8.3 MiB
metadata snapshot. The server is not running and nothing else is writing;
backup, restore and the stores share one disk. Same 4 vCPU shared machine as
above, Postgres 16 on the same host, release build. One run each.

| Step | SQLite metadata | Postgres metadata |
|---|---|---|
| `backup`, first (empty pool: all 50 000 blobs copied, then the check) | 15.7 s | 15.2 s |
| `backup` again, nothing new (two listings, the snapshot, the check) | 8.8 s | 8.0 s |
| `backup-verify` | 3.9 s | 3.8 s |
| `backup-verify --rehash` | 3.8 s | 3.8 s |
| `restore` (copy 50 000 blobs, load metadata, check) | 15.3 s | 16.6 s |
| `verify --full --rehash` on the restored stores | 20.3 s | 33.1 s |

Reading the numbers: the blob copy is bound by per-object cost (50 000 files of
about 450 bytes), so expect time to follow blob count on a filesystem, and
bytes and round trips on S3, rather than repository size in MiB. The second
backup shows the fixed cost of a run when nothing changed: listing both blob
stores, streaming the metadata into the snapshot file, and the closure check,
which is the same history walk as `backup-verify` and scales with changesets and
tree nodes. `--rehash` adds little here because the files are tiny. For a
restore drill, plan on `restore` plus `verify --full --rehash`: about 36 s on
SQLite and 50 s on Postgres for this store. The metadata load is one transaction
of batched inserts (500 rows per statement). `verify --full` is slower on
Postgres than on SQLite here because it reads every row over a connection
rather than from a local file; that is `verify`'s cost (see above), not the
restore's.

## Soak run

`leep-soak` (ADR 0022, `docs/OPERATIONS.md`) runs a swarm against a real
`leep-server`, so these numbers include Postgres, the filesystem blob store,
HTTP and 52 competing clients, which the benchmarks above leave out.

Machine: the 4 vCPU Intel Xeon @ 2.80GHz with 15 GB RAM used above, a virtual
machine that was not otherwise idle (load average 1 to 3 before each run).
Postgres 16.15 on the same host with its default settings (`shared_buffers`
128MB, `fsync` on), `leep-server` release build with `--cache-bytes` 32 MiB and
`--request-timeout 8s`, blobs on the root disk, and the harness and every agent
on the same four cores. Workload: `leep-soak --duration 16m` (defaults: 50 HTTP
agents and 2 `leep` CLI agents, mean think time 6 s, a 3025-file repository,
signatures and review enforced on `release`, GC every 5.3 minutes and
`derive-search main` every two). The chaos column is `--duration 6m --chaos
--chaos-restarts 4`. One run each, not a statistical sample; expect the same
shape and noise of tens of percent.

| | 16 minutes | 6 minutes with restarts |
|---|---|---|
| Lands acknowledged (lands per second) | 5691 (5.9) | 2164 (6.0) |
| HTTP requests per second | 132 | 139 |
| `land` request p50 / p95 / p99 / max | 4.9 / 551 / 1270 / 2753 ms | 6.1 / 777 / 1373 / 1752 ms |
| Whole land including conflict redo, p50 / p99 | 52 / 1260 ms | 54 / 1413 ms |
| Server view: attempts per land, CAS losses | 1.00, 0 | 1.00, 0 |
| Server view: land mean, of which waiting for the ref lock | 85 ms, 52 ms | |
| Fast-forward / replayed lands | 3562 / 1808 | 1286 / 758 |
| Conflicts answered (stacks redone) | 5 | 1 |
| 5xx | 0 | 0 |
| Restarts (graceful, SIGKILL); requests attributed to them | | 3, 1; 153 (151 refused or dropped connections) |
| Server RSS first, last, max | 38.8, 120.5, 122.0 MiB | |
| RSS slope over the second half (limit 64 MiB/h) | 14.2 MiB/h over 475 s | not judged (restarts) |
| Server CPU, mean; blob cache hit ratio | 0.61 cores; 98% | 0.60 cores; 96% |
| Database size | 8.5 to 418 MiB | 8.4 to 147 MiB |
| Blob directory | 6.8 to 153 MiB | 6.8 to 62 MiB |
| GC runs (changesets scanned), time each | 2 (3746, 8091), 46 s and 78 s | 2 |
| Blobs condemned and deleted by GC | 272 | 97 |

The land p99 is flat across the sixteen per-minute windows (0.5 to 1.6 s, with
a median of 4 to 11 ms in each), so latency did not creep as history grew to
8000 changesets. The p95 and p99 are mostly lands that replayed: a land that
lost a race replays its stack under the ref's lock (mean 52 ms of waiting), and
a handful a minute are stacks some dozens of changesets behind.

Per route (same run; p50 / p99): `changeset.create` 18 / 74 ms, `blobs.put` 2.3 /
9.6 ms, `file` 0.7 / 3.8 ms, `tree` 0.7 / 3.7 ms, `ref.get` 0.7 / 3.8 ms,
`last-change` 12 / 272 ms, `log` by path 19 / 260 ms, `blame` 27 / 328 ms, `search`
(token or identifier at a recent head) 142 / 590 ms. Deriving the path-history
index takes 15.6 ms per changeset and the skip list 3.9 ms; generation,
last-merge and trigram rows are under a millisecond. `derive-search main` takes
0.03 to 0.5 s each time. A `leep` checkout (`init`) of the repository takes about
5 s, a `sync` 0.3 s, a `commit` 55 ms.

**Capacity of one ref.** A fast-forward land is 5 ms, but lands to one ref were
serialized and a replay costs more, so this machine sustained about 6 lands per
second to one ref at the latencies above (measured before group commit; see
"Concurrent lands on one ref" for the swarm without think time); 50 agents with a mean think time of 6 s
offer that. The same swarm with a first version of the workload (branches that
lived for dozens of iterations, so merging one landed a stack hundreds of
changesets behind) queued: the land lock was held for seconds per stale land,
p99 reached the 8 s request timeout and an agent's land stalled for 90 s.
ADR 0022 has the breakdown. The cost of a stale land is a few reads per
changeset of distance, so it grows with how long work stays unlanded, not with
the size of the tree.

**Growth.** The database grew 72 KiB per acknowledged land (418 MiB over 5691
lands), the blob directory 26 KiB. In the 6-minute run's 4389 changesets the
`derived` rows were: `tree-trigrams-v1` 74 MB (7832 rows of 9.9 KB, the search
index of each changed directory, built by searches and warmups), `history-node-v1`
41 MB (15 978 rows of 2.7 KB, the path-history nodes of every changed
directory), blame cache 5.9 MB, `blob-trigrams-v1` 5.7 MB, skip lists 1.8 MB;
everything else is under 150 KB. A hundred-file directory that changes in every
land is rewritten as a whole in both indexes, which is where the bytes come from.
Plan for roughly 70 KiB of database per land at this directory width (about
70 GB per million lands); `docs/OPERATIONS.md` has the same figure.

**Before the `blame` fix.** The first 16-minute run, same configuration,
failed after seven minutes: `blame` walked every ancestor, took 3.4 s on average
at 4400 changesets (1.4 s for a file untouched since the import, cached or not),
and land p50 rose from 5 ms to 6 s with 54 requests hitting the request timeout.
After the fix a blame is 12 ms cold and 3 ms cached on the same history, and
the run above is flat.

## Concurrent lands on one ref

`leep-land-bench` (in `crates/leep-soak`) runs N agents against a running
server. Each agent loops: read `main`, upload one blob, create a changeset on
that head writing its own file (`agents/a<i>/f`, so nothing conflicts), and
land it onto `main`. Every land except the first of a round is a replay, since
the other agents moved the head meanwhile. The tables report lands per second
over 10 s per N (after a one-second warm-up), the land request's latency, the
upload and create latencies of the same loop, and from the server's metrics
the CAS losses, the mean time a land waits for its batch and the mean batch
size:

```sh
cargo build --release -p leep-server -p leep-soak
target/release/leep-server --meta <url> --blobs file:///tmp/b --listen 127.0.0.1:7391 \
  --metrics-listen 127.0.0.1:7392 --warm-interval 0 --request-timeout 0 &
target/release/leep-land-bench --server http://127.0.0.1:7391 \
  --metrics http://127.0.0.1:7392 --agents 1,4,16,64 --duration 10 --missing 90000
```
`--missing 90000` first times `POST /v1/blobs/missing` with 90,000 hashes
that were never stored, three times.

**Several servers on one ref.** `--server` and `--metrics` take
comma-separated lists; agent `i` talks to server `i % count`, and the
counters are summed over the servers. The instances share one database and
one blob directory. Since this change the bench also keeps the latency of
lands still waiting when the window closes (every agent finishes its land
before stopping), reports lands per server, and counts *stalled agents*,
those with no land answered inside the window; lands per second still counts
only lands answered inside it.

Local 4-vCPU Xeon shared with other agents' builds (load average 9 to 24),
Postgres 16 on the same machine, blobs on ext4, `05b7630`, release build,
`--agents 8,64,256 --duration 20` on a fresh database and blob directory
per run, three rounds with the server-count order rotated. Cells are the
median of the three runs, with the range in brackets; latencies in ms:

| Servers | Agents | Lands/s | Land p50 | Land p99 | Land max | CAS losses | 409 retries | Stalled agents |
|---|---|---|---|---|---|---|---|---|
| 1 | 8 | 147 (102–159) | 29 (23–33) | 101 (72–259) | 463 (444–1184) | 0 | 0 | 0 |
| 1 | 64 | 201 (185–265) | 194 (141–218) | 460 (383–493) | 590 (528–976) | 0 | 0 | 0 |
| 1 | 256 | 125 (99–163) | 1769 (1396–2031) | 2175 (2002–3028) | 2190 (2040–3080) | 0 | 0 | 0 |
| 2 | 8 | 84 (56–86) | 25 (25–28) | 91 (67–323) | 22101 (21602–22965) | 26 (24–38) | 3 | 4 of 8 |
| 2 | 64 | 170 (169–190) | 112 (96–117) | 564 (474–588) | 25702 (22820–30459) | 8 (6–16) | 0 | 32 of 64 |
| 2 | 256 | 147 (132–147) | 602 (595–692) | 23070 (22837–25390) | 23137 (22878–25426) | 9 (8–14) | 0 | 128 of 256 |
| 3 | 8 | 59 (54–96) | 19 (17–22) | 55 (37–319) | 22035 (21888–22552) | 67 (67–83) | 2 (1–2) | 5 (4–6) of 8 |
| 3 | 64 | 170 (166–180) | 71 (66–78) | 21480 (21289–22024) | 23051 (22579–23293) | 34 (34–49) | 0 | 43 (42–43) of 64 |
| 3 | 256 | 146 (138–163) | 383 (338–397) | 24401 (23530–24761) | 24584 (23716–24989) | 24 (23–28) | 0 | 171 of 256 |

Adding servers does not add throughput, and it starves agents: in every one
of the 18 multi-server runs one instance answered every land inside the
window (lands per server `0 / 3410`, `0 / 0 / 3258` and so on), and the
agents of the other instances waited for the whole window. Their lands
finished only when the winning instance's agents stopped, 21 to 30 s after
they were sent, or ran out of the 32 attempts and answered 409 (the bench
then lands again). The lands per second and p50 above are the winner's
agents alone, which is why they look no worse than one server: their
batches are smaller (15 at 64 agents with 2 servers, 10 with 3, against 32
with one) and come round faster.

Why the loser never wins, from per-attempt timers in a profiling build
(`LEEP_LAND_PROFILE`, not merged; medians, ms):

| Batch | Lands | Attempt | Prefetch | Replays | of which landed-copy scan | Blob store | Changesets and rows | CAS and ref log |
|---|---|---|---|---|---|---|---|---|
| 1 server, 64 agents | 28 | 170 | 14 | 108 | 0.8 | 31 | 3.8 | 2.7 |
| 1 server, 256 agents | 64 | 417 | 23 | 340 | 5.4 | 37 | 5.3 | 3.6 |
| 2 servers, 64 agents, winner | 16 | 74 | 7 | 36 | 0.2 | 21 | 2.5 | 2.2 |
| 2 servers, 64 agents, loser (attempt 2 to 19) | 30 | 754 | 5 | 671 | 465 | 49 | 4.1 | 1.1 |
| 2 servers, 256 agents, loser (attempt 2 to 12) | 64 | 1058 | 6 | 948 | 467 | 135 | 9.0 | 1.3 |

The winning instance moves the ref every 70 to 80 ms; a losing attempt
takes 0.75 to 1 s between reading the head and the swap, so it always finds
the head moved. Each loss makes the next attempt slower: the losing lands
fall further behind the head, and the landed-copy scan (ADR 0021, 0032)
walks every changeset the head gained since their base, up to its bound of
1024, which is half the attempt by the second or third loss. All of the
losing instance's agents are waiting, so its batch is always all of them,
and its replays onto a head further away cost more (7 to 15 ms each, against
2 to 5). The backoff (at most 200 ms) does not break the cycle, because the
winner never pauses. With one server, the time of a batch at 64 and more
agents is replays (65 to 80%), then storing the staged tree blobs with their
fsync and condemnation read (10 to 20%), the prefetch (5 to 8%), the
changeset and derived-row write (1 to 3%) and the swap with its ref log
rows (1 to 2%); the landed-copy scan is under 2%.

As far as the bench checks, correctness held: every land was answered
`Landed` (after the 409s above), and none conflicted or errored. Without
`--land-coordination on`, route each hot ref's lands to one instance
(`docs/RUNBOOKS.md`).

**With coordination (ADR 0056).** The same bench, every server of a
multi-server run started with `--land-coordination on --advertise-url
http://127.0.0.1:<port>/ --peer-url-prefix http://127.0.0.1:` (1 server: off,
as above). Same local 4-vCPU Xeon, shared with other agents' builds and tests
(load average 3 to 12 during the rounds), Postgres 16 on the same machine,
blobs on ext4, release build of the code review's revision (lease calls on
their own connections, takeover at the TTL), `--agents 8,64,256 --duration
20`, a fresh database and blob directory per run, three rounds with the
server-count order rotated (1 2 3, 2 3 1, 3 1 2). Cells are the median of the
three runs, range in brackets; latencies in ms. "Agents" is the total,
spread round-robin over the servers:

| Servers | Agents | Lands/s | vs 1 server | Land p50 | Land p99 | Land max | CAS losses | 409 retries | Stalled agents |
|---|---|---|---|---|---|---|---|---|---|
| 1 | 8 | 231 (193–238) | | 19 | 39 | 231 | 0 | 0 | 0 |
| 1 | 64 | 316 (297–316) | | 132 | 207 | 442 | 0 | 0 | 0 |
| 1 | 256 | 179 (179–192) | | 1297 | 1463 | 1483 | 0 | 0 | 0 |
| 2 | 8 | 194 (170–199) | 84% | 24 | 48 | 74 | 0 | 0 | 0 |
| 2 | 64 | 256 (251–261) | 81% | 184 | 255 | 310 | 0 | 0 | 0 |
| 2 | 256 | 163 (147–173) | 91% | 1406 | 1563 | 1607 | 0 | 0 | 0 |
| 3 | 8 | 174 (170–174) | 75% | 27 | 52 | 104 | 0 | 0 | 0 |
| 3 | 64 | 251 (240–254) | 80% | 183 | 252 | 281 | 0 | 0 | 0 |
| 3 | 256 | 157 (154–157) | 88% | 1463 | 1744 | 1798 | 0 | 0 | 0 |

Starvation is gone. Not one agent stalled in any of the 18 multi-server runs,
against 4 to 171 per run before. Land max is at most 1.2 times one server's,
where it was 22 to 30 s. No swap was lost and no land was answered 409.
Lands per server are even (for example `1664 / 1664`, `1032 / 1046 / 1058`),
where before one server answered all of them.

**Lease handovers.** Six more runs of 2 and 3 servers at 256 agents (169.6,
166.4 and 160.0 lands/s with 2 servers; 176.0, 156.8 and 156.8 with 3) each
took the lease once and ended at epoch 1: no handover. An earlier round had
reported 2 to 4 acquisitions per run. Those were not handovers: lands that
arrive together all claim the free lease at the start, each claim succeeded
as the same holder at epoch 1, and each was counted. Only the first claim of
an epoch counts now. Lease calls also use connections of their own, so a
renewal can no longer queue behind 256 agents' uploads for the takeover
window. Six more such runs after the lease table became the generic
`leases` table, on a busier host (load average 8 to 26), again took the
lease once each and lost none.

**Throughput.** It is 75 to 91% of one server's at the same total number of
agents, short of the 95% target ADR 0056 set. All the processes share one
loaded 4-vCPU host, and each forwarded land costs two more HTTP exchanges on
it: the follower takes the client's request, sends it to the leader and
relays the answer, on the same CPUs as the leader's replays, which are what
limits a ref. On one host the extra servers add work and no CPU. Whether
coordinated servers reach 95% must be measured with the servers on separate
hosts before `--land-coordination on` is recommended as the multi-server
default. A direct comparison on one host: two coordinated servers, and 8
agents landing through the leader, then through the follower, then through
the leader again. The first run through the leader started on a new
database:

| Agents land through | Lands/s | Land p50 ms |
|---|---|---|
| the leader | 140 / 237 | 25.6 / 18.1 |
| the follower | 196 | 24.6 |
| the follower, before the fix below | 124 | 43.8 |

One agent sees about 3 ms more through the follower (2.0 to 2.4 ms against
5.3 to 5.7 ms).

**Lands created on another server.** The first multi-server round ran at 54
to 78% of one server. The leader had never seen the changesets of forwarded
lands, which were created through other servers. So it read their parents
and generations one at a time during the replay. Without the generations,
it also skipped the batch's prefetch of rebase links, and the landed-copy
scans read those row by row. A batch now first learns the parents and
generations of the changesets it has not seen, in one round of batched
reads. With 8 agents landing through a follower that raised throughput from
122 lands/s to 147.

**Per-directory flushes (ADR 0048).** After ADR 0044, with 64 agents and
10-file changesets (`--files 10`) create p50 was about 25% worse than before
it. Timers on the create path put 20 to 44 ms of a create's 51 to 93 ms
server time in its flush: one sync wave of every directory dirtied since the
last (80 to 122, 21 to 40 ms), of which the create needed about 13. Waves
started as soon as a flush asked, so starting them eagerly was not the fix:
a build that ran waves continuously in the background improved create p50
(129 ms against 156 for `main`, against 108 for per-directory flushes, in
the same four rounds) only by keeping waves smaller. A flush now syncs only
the directories of the blobs its caller wrote or names and shares syncs
already running; a create's flush takes 3 to 6 ms, under the condemnation
read beside it, and mean server time per create at 64 agents fell from 74 to
56 ms (median of eight 5-second windows, alternating builds).

Same local 4-vCPU Xeon, shared with other agents' builds and benchmarks
(load average 7 to 12 during these rounds, up to 28 in earlier ones),
Postgres 16, blobs on ext4, `--files 10 --duration 10`. Six alternating
rounds of each build; cells are medians, p50 / p99 in ms. Before is `04d8312`
(the parent of ADR 0044's change), `main` is `d958eae`:

| Agents | Build | Lands/s | Land p50 / p99 | Put p50 / p99 | Create p50 / p99 |
|---|---|---|---|---|---|
| 1 | before | 12.3 | 3.3 / 10.7 | 5.6 / 17.6 | 10.0 / 22.4 |
| 1 | main | 17.4 | 3.0 / 7.7 | 3.8 / 11.4 | 10.2 / 24.0 |
| 1 | per-directory | 9.0 ¹ | 4.2 / 12.7 | 8.0 / 19.3 | 16.1 / 34.2 |
| 8 | before | 47.9 | 39.4 / 89.7 | 9.4 / 25.1 | 17.2 / 45.2 |
| 8 | main | 54.1 | 50.6 / 180 | 5.8 / 17.7 | 22.5 / 77.7 |
| 8 | per-directory | 52.9 | 47.4 / 103 | 6.7 / 22.5 | 20.0 / 47.8 |
| 64 | before | 66.8 | 315 / 515 | 45.0 / 113 | 99.4 / 212 |
| 64 | main | 69.5 | 378 / 788 | 30.4 / 128 | 143 / 275 |
| 64 | per-directory | 62.2 | 399 / 774 | 39.5 / 91.2 | 135 / 235 |

¹ Single-agent runs on this machine fall into two modes for every build
(about 17 lands/s and a 10 ms create, or about 9 lands/s and a 16 to 19 ms
create, for a whole run); four of the six per-directory runs and one or two
of each other build's landed in the slow one. Three further alternating
1- and 8-agent rounds with timers put `main` and per-directory flushes level:
create p50 10.5 / 12.2 / 18.5 ms against 11.0 / 7.6 / 19.8, server time per
create 11.8 to 13.0 ms against 10.0 to 14.7, flush 4.6 to 4.9 ms against 2.8
to 3.6.

At 64 agents the create p50 medians of three sets of rounds were 119, 127
and 99 ms before, 181, 156 and 143 ms on `main`, and 137, 108 and 135 ms
with per-directory flushes; single rounds of one build ranged over 70 to
170 ms. The client's create time is about twice the server's: on this
machine the rest is waiting for a CPU, which is also why moving the flush
off the critical path shows up more clearly in the server's timers than in
the bench. Lands per second and land latency moved within the noise; no run
lost a CAS or answered 409.

**Write path (ADR 0044).** After staged batches, on a 4-vCPU VPS (Postgres
16, blobs on a real disk) 64 agents landed about 117 times a second and the
limit was the agents' own requests: put p50 66 to 110 ms, create p50 130 to
215 ms (one agent: 6.5 and 10.5 ms). Timers on the put and create paths and
a `perf` profile of the server at 64 agents (local run) found:

- Every put fsynced its shard directory after the rename, and every create
  wrote three or four tree nodes, each with its own file and directory
  fsync. Nothing needs an upload's directory synced until a changeset names
  the blob.
- `missing_blobs` checked existence one hash at a time: a blocking task per
  hash and, for every miss, a rescan of `packs/` under a lock (25 to 80 µs
  each), 2.2 to 2.9 s for 90,000 hashes on the VPS and 7 to 11 s on the
  loaded local machine. The batched condemnation read before it (one query
  of 90,000 keys) took 0.2 to 0.3 s in Postgres.
- A put made three round trips in turn: the blob write (six hops to the
  blocking pool through `tokio::fs`), the condemnation read, the claim write.
- Under load each Postgres round trip took 5 to 15 ms, but Postgres itself
  was mostly idle (10 of 16 pooled connections idle, the rest waiting on the
  server) and raising the pool from 16 to 48 connections changed nothing
  beyond the noise: the server was short of CPU, most of it (30% of samples)
  in the kernel scheduling threads, not in the pool. A separate pool for the
  land leader would not have helped here and was left out.

Fixed: a put syncs only its file and records the directory, and a flush
before every changeset write syncs the recorded directories in one wave
shared by every request waiting (`BlobStore::flush`); a create's tree nodes
and the contents it names share one wave. The blob write is one blocking
task. The claim is written alongside the condemnation read. `missing_blobs`
runs in phases over all hashes (condemnation rows in parallel chunks, fences
of the few with a row 64 at a time, existence in one batched
`contains_many` that stats in a few tasks and rescans the packs once,
claims), keeping each hash's order.

Same local 4-vCPU Xeon as below, shared with other agents' builds and tests
(load average 6 to 8 throughout), Postgres 16, blobs on ext4. Before is
`main` with staged batches; run alternately, two rounds, both shown
(round 1 / round 2; latency cells read before → after):

| Agents | Lands/s before | Lands/s after | Put p50 ms | Put p99 ms | Create p50 ms | Create p99 ms |
|---|---|---|---|---|---|---|
| 1 | 40 / 77 | 110 / 84 | 9.3 / 3.5 → 1.8 / 3.0 | 20.7 / 8.7 → 5.6 / 6.5 | 8.1 / 5.2 → 4.0 / 5.2 | 20.1 / 11.7 → 9.5 / 10.9 |
| 4 | 115 / 72 | 98 / 135 | 4.9 / 7.2 → 3.8 / 3.1 | 14.8 / 23.7 → 15.6 / 8.3 | 7.2 / 11.4 → 9.4 / 7.8 | 17.9 / 30.5 → 31.5 / 15.1 |
| 16 | 162 / 139 | 175 / 239 | 13.0 / 14.3 → 7.6 / 6.3 | 36.8 / 57.7 → 28.9 / 17.8 | 20.5 / 23.1 → 24.3 / 19.9 | 52.1 / 75.9 → 70.1 / 36.0 |
| 64 | 184 / 160 | 170 / 231 | 39.8 / 42.3 → 22.2 / 18.9 | 121 / 139 → 118 / 45 | 76.7 / 93.1 → 81.4 / 64.8 | 169 / 181 → 202 / 123 |

`POST /v1/blobs/missing`, 90,000 never-stored hashes in one request, three
runs each round: 9.2 to 11.6 s / 6.8 to 7.3 s before, 0.34 to 0.44 s / 0.35
to 0.40 s after. What is left is mostly the condemnation lookup in Postgres
(one index probe per key) and parsing the 6 MB request.

No run lost a CAS or answered 409. Uploads are faster at every agent count,
about half the time at 16 and 64 agents. Creates and lands per second at 4
to 64 agents moved within the machine's noise (the two rounds disagree more
than before and after do): a create now waits for a sync wave that holds
every directory written since the previous one, by all agents, instead of
only its own syncs, so under heavy load it trades its own fsyncs for a share
of a larger wave. On storage where each fsync is slower (the VPS: 1.3 to
2 ms per directory sync) the saving per upload and per create is larger.
Earlier runs during the work, with lower load, gave 300 to 320 lands/s at 64
agents against 184 to 220 before.

**Staged batches (ADR 0043).** Group commit (below) made the ref move once per
batch, but each replay inside the batch still went to the stores: on a 4-vCPU
VPS (Postgres 16, blobs on a real disk) throughput was a flat 56 to 62 lands/s
at 1, 4, 16 and 64 agents, batch mean 32 at 64 agents, land p50 0.9 s and lock
wait 0.3 s. A batch of 32 took half a second. Timers in a local run of the
same shape (Postgres, 64 agents, 45 lands/s) put 16 ms on each land in a batch:
9 ms storing its replayed copy (three tree nodes written and fsynced, the
condemnation read after them, the creation inputs, one transaction for the
changeset and its rows), 4 ms in the first landed-copy scan of each batch
(one `rebased-origin-v1` read per changeset the previous batch added), 3 ms of
reads of the land's changeset and trees and the merge itself (0.5 ms). Each
read or write was a round trip waiting for a connection of a pool the 64
agents' uploads and creates also use. Trees were already patched along the
changed paths only; computing a replay was never the cost.

A batch now replays into a staging layer that keeps writes in memory and
serves them back, and stores everything once before the swap: one wave of
blob writes (then the GC rescue check), one `put_changesets_with_derived`.
It also reads its lands' changesets and root trees and the head's rebase
links in one round of batched reads. A replay in a batch then costs about
2 ms (merge 0.7, building and staging the copy 0.6, reads 0.3 to 0.6), the
landed-copy scans nothing, and a batch of 32 about 100 to 140 ms: the replays,
20 to 45 ms of store (blobs 18 ms, metadata 4 to 16 ms), 20 ms of prefetch and
a few milliseconds each for the ref read and swap, all of them waiting for
pool connections behind the agents' uploads and creates.

Same local 4 vCPU Xeon as below, shared with other agents' builds and
benchmarks (load average 4 to 12), same harness. Before is `main` with group
commit, after is staged batches; run alternately, two rounds, both shown
(round 1 / round 2):

| Store, agents | Lands/s before | Lands/s after | Land p50 ms before / after | p99 ms before / after | Put p50 ms after | Create p50 ms after | Lock wait mean ms before / after | Batch mean before / after |
|---|---|---|---|---|---|---|---|---|
| Postgres, 1 | 96 / 71 | 66 / 86 ¹ | 2.0 / 2.3 | 5 / 6 | 4.4 | 7.0 | 0.0 / 0.0 | 1.0 / 1.0 |
| Postgres, 4 | 109 / 70 | 83 / 115 | 19-36 / 19-27 | 72-199 / 43-52 | 4.8-7.3 | 7.6-10.6 | 4-8 / 5-9 | 2.0 / 1.6 |
| Postgres, 16 | 114 / 69 | 186 / 216 | 112-194 / 42-44 | 262-388 / 86-312 | 9.3-10.1 | 15.9-16.8 | 48-51 / 9-11 | 8.0 / 6.9-7.5 |
| Postgres, 64 | 70 / 58 | 229 / 215 | 824-937 / 173-192 | 1029-1108 / 270-398 | 27-29 | 62-64 | 79-107 / 35-37 | 32 / 31 |
| SQLite, 1 | 75 / 44 | 60 / 49 | 1.8-2.1 / 1.9-2.1 | 5-12 / 8-12 | 4.5-4.6 | 7.1-7.2 | 0.0 / 0.0 | 1.0 / 1.0 |
| SQLite, 4 | 102 / 113 | 147 / 86 | 20-21 / 13-23 | 41-49 / 30-49 | 3.8-6.9 | 5.8-10.8 | 4-5 / 4-7 | 1.7 / 1.3-1.4 |
| SQLite, 16 | 103 / 128 | 197 / 125 | 92-110 / 38-60 | 166-444 / 79-132 | 7.9-14.6 | 13.1-20.7 | 33-43 / 13-21 | 7.5 / 5.1 |
| SQLite, 64 | 96 / 90 | 199 / 199 | 564-598 / 188-190 | 686-721 / 300-340 | 30-33 | 75-82 | 224-231 / 48 | 32 / 25-26 |

¹ The lone land does the same store calls as before (no prefetch, nothing to
store for a fast-forward). The first two rounds put it at 42 and 32 lands/s
after a Postgres checkpoint from the previous run's dropped database; three
back-to-back alternating 6 s runs gave 62 / 66, 86 / 86 and 75 / 75 lands/s,
p50 1.8 to 2.4 ms on both, which the row shows.

No run lost a CAS or answered 409. At 16 and 64 agents throughput is now
2 to 4 times what it was and grows with the batch instead of staying flat;
land p50 at 64 agents fell from about 0.9 s to 0.18 s. At 4 agents the loop is
bound by its own latency (upload, create, land in turn), not by the batch.
What is left per batch is mostly round trips that queue for one of the 16
pool connections behind the agents' own uploads and creates (whose latency
rises from 4 and 7 ms at one agent to 30 and 60-80 ms at 64): a leader that
did not share the pool, or creates that cost fewer round trips, are the next
steps. On the VPS, where each fsync is slower, storing a batch's blobs as one
concurrent wave instead of a wave per land should matter more than here.

**Group commit (ADR 0032).** Same 4 vCPU Xeon @ 2.80GHz as above, shared with another agent's builds (load
average 2 to 6), harness and server on the same cores; a fresh database per
run, Postgres 16 on a Unix socket or SQLite in WAL mode. Before and after were
run alternately, two rounds each; the table shows the second round (the first
agreed within the noise except a cold N = 1 start). Before is the per-ref land
lock, after is group commit (ADR 0032):

| Store, agents | Lands/s before / after | p50 ms before / after | p99 ms before / after | Batch mean |
|---|---|---|---|---|
| Postgres, 1 | 128 / 130 | 1.6 / 1.6 | 3.8 / 4.1 | 1.0 |
| Postgres, 4 | 146 / 185 | 20 / 14 | 35 / 24 | 2.0 |
| Postgres, 16 | 78 / 181 | 197 / 76 | 265 / 105 | 8.0 |
| Postgres, 64 | 41 / 154 | 1565 / 350 | 1680 / 403 | 32 |
| SQLite, 1 | 135 / 128 | 1.3 / 1.4 | 4.1 / 4.4 | 1.0 |
| SQLite, 4 | 130 / 147 | 20 / 16 | 48 / 35 | 1.7 |
| SQLite, 16 | 67 / 121 | 230 / 97 | 323 / 189 | 7.6 |
| SQLite, 64 | 35 / 122 | 1824 / 422 | 2052 / 614 | 32 |

No run, before or after, lost a CAS or answered 409: lands in one process
never raced each other, before or after. Throughput fell with N because each
land's work grew with N. A land whose changeset is behind the head looks for a
copy an earlier attempt may already have landed (the idempotency scan of ADR
0021): it walks the head's ancestors down to the changeset's generation,
reading each one's `rebased-origin-v1` row and parents, two reads per
changeset of distance. With N agents a changeset is about N lands behind, so
under the lock each land cost about 5 ms plus 0.35 ms per agent on Postgres. A
build with the scan switched off held SQLite at 131 lands/s at N = 64 (51 with
it, in the same session), which located the cost.

A batch replays its lands one after another on the head the previous one
left, so the scans of one batch walk the same stretch of history: they share
the `rebased-origin-v1` rows already read (parents come from the process-wide
ancestry cache), the first land of a batch pays the walk and the others only
the few changesets the batch added. One ref read and one commit serve the
batch. What remains per land is the replay itself (merge, write the copy), so
throughput stays near the single-agent rate as N grows, and latency at N = 64
is about two batches of replays instead of 64 lands. A lone land does the same
work as before plus a task spawn and a channel send, within the noise.

**Linger.** Waiting 0.5 or 2 ms before taking a batch, so more lands join it,
did not raise throughput at N = 64 beyond the noise (152 and 158 lands/s against
142 in the same session on SQLite) and cost a lone land its whole wait (p50 3.2
and 5.3 ms against 1.3, 99 and 63 lands/s at N = 1 against 138). Batches fill on
their own: lands arriving while a batch replays form the next one. The server
does not linger.

## Many-agent workload

`leep-swarm` (in `crates/leep-soak`) simulates a team of agents rather than a
land loop: thousands of async agents, each a cheap task with its own seeded
choices, against one or more running servers. Each agent repeats a cycle:
think, sync its working copy (read the ref, list its own files at the head),
make `--reads` reads drawn from `--read-mix` (log, with a hot path half the
time; files; blame; search; diff from its last base), think, upload
`--files` blobs of `--blob-bytes`, create a changeset on a head up to
`--stale` observed heads behind the newest, and land it. Before every
operation it thinks for an exponentially distributed time with mean
`--think-ms` (0 is a burst). A share `--hot-fraction` of the files written
are one of `--hot-files` shared files, which is where conflicts come from.
A land answered 409 is sent again after a short pause; one that times out,
loses its connection or gets a 5xx is resent the way a client would, with
its land id (ADR 0057) unless `--land-id false`. A read refused because its class is full
(503 with `Leep-Refused`, ADR 0060 and ADR 0074) is not sent again: it is
reported under *shed reads* by the server's class (`search`, `blame`,
`log_filtered`), and the agent waits its `Retry-After` plus up to half
again before its next operation, so shed agents do not spin.

Every land writes a unique marker (its message, `swarm <run> a<agent> s<seq>`).
After the window the generator walks the target ref's whole history and
reports *double lands* (a marker found more than once) and *lost lands* (a
land answered `landed` whose marker is absent); with land ids on it exits
non-zero if either is above zero, and always if a land is lost.

It reports lands per second (answered inside the window), p50 and p99 of
every operation, conflicts, 409s, resends, the servers' CAS losses, batch
size and lands answered from a recorded id, lands per server, *stalled
agents* (sent a land inside the window and had none answered there) and,
separately, *incomplete cycles* (agents that sent no land inside the window:
still thinking, reading or building one when it closed). With
`--database-url` pointing at the Postgres metadata store it also reports:

- **Warmer lag**, sampled every `--lag-every` seconds: the head's generation
  minus that of the newest head the run has seen (the generator keeps the
  last 4096) that has a `history-tree-v4` row (path history) or a
  `log-filter-v1` row. A sample is one ref read, one indexed query per kind
  and a changeset read per generation not yet known, so it does not load the
  server. Queries derive what they need, so the lag is the index's, not only
  the warmer's.
- **Bytes per land**: the growth of `pg_database_size` over the window, and
  of the logical bytes (keys and values) of what the write path stores
  (changesets, ref log, refs and their `root_tree`, `generation`, `skiplist`
  and `rebased-origin-v1` rows) and of every other derived row (indexes that
  reads and the warmer build), each divided by the lands answered `landed`.
  Tree nodes live in the blob store and are not counted.

`--json FILE` writes the same report as JSON.

```sh
cargo build --release -p leep-server -p leep-soak
target/release/leep-server --listen 127.0.0.1:7471 --metrics-listen 127.0.0.1:7472 \
  --meta postgres://localhost/swarm --blobs file:///var/tmp/swarm/blobs --meta-pool-size 32 &
target/release/leep-swarm --server http://127.0.0.1:7471 --metrics http://127.0.0.1:7472 \
  --database-url postgres://localhost/swarm \
  --agents 2000 --think-ms 2000 --duration 60 --ramp 20 \
  --read-mix log=3,files=3,blame=1,search=1,diff=2 --reads 4 --files 2 \
  --hot-files 8 --hot-fraction 0.02 --stale 4
```

Several `--server` URLs (with their `--metrics`) share the agents round
robin, as in `leep-land-bench`. The target ref is created with a 200-file
tree and the hot files when absent.

**Smoke test, not a baseline.** These numbers show the generator works and
what it reports; they are not a performance baseline. They come from a
shared 4-vCPU Xeon (2.8 GHz, 15 GB) on which other agents were building and
testing: the load average was 12 before the runs and 13 to 21 during them,
and the generator itself (thousands of tasks) shared the same four cores.
Each configuration ran once, so differences under well over 20% mean
nothing. The real baseline will be run on the Linux store on an idle host,
three runs or more per configuration.

Setup: one server, Postgres 16 on the same machine, blobs on ext4, release
build of this branch, a fresh database and blob directory per run, server
defaults (warmer every 30 s with search warming, 256 MiB blob cache) and
`--meta-pool-size 32`. Generator defaults (`--reads 4`, the mix above,
`--files 2` of 512 bytes, 8 hot files at 2%, `--stale 4`, 30 s request
timeout), 2 s think time and land ids on, except where named.

| Run | Lands | Lands/s | Land p50 / p99 ms | Conflicts | Resends | Batch mean | Stalled agents | Incomplete cycles | Double / lost lands | Lag path history p50 / max | Lag log filter p50 / max | DB bytes / write bytes / index bytes per land |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 500 agents, 60 s | 1420 | 23.7 | 342 / 1634 | 0 | 0 | 4.6 | 0 of 500 | 0 | 0 / 0 | 217 / 308 | 733 / 1167 | 8,166 / 1,815 / 2,822 |
| 2000 agents, 60 s | 1313 | 21.9 | 10883 / 49927 | 48 | 381 | 64.0 | 284 of 2000 | 574 | 0 / 0 | 890 / 1448 | 1020 / 1578 | 5,143 / 1,639 / 1,121 |
| 2000 agents, no search reads | 853 | 14.2 | 29305 / 89206 | 90 | 2164 | 53.8 | 1128 of 2000 | 0 | 0 / 0 | 434 / 617 | 845 / 1280 | 5,048 / 1,598 / 1,470 |
| 256 agents, no think time, 30 s | 1107 | 36.9 | 249 / 1223 | 18 | 0 | 6.0 | 0 of 256 | 0 | 0 / 0 | 272 / 318 | 555 / 1127 | 7,877 / 1,790 / 2,304 |
| same, land ids off | 832 | 27.7 | 412 / 1385 | 16 | 0 | 7.0 | 0 of 256 | 0 | 0 / 0 | 253 / 281 | 430 / 801 | 7,900 / 1,707 / 2,250 |

Reads, p50 / p99 ms:

| Run | sync | log | files | blame | search | diff | upload | create |
|---|---|---|---|---|---|---|---|---|
| 500 agents | 45 / 310 | 191 / 17492 | 24 / 283 | 657 / 17862 | 9259 / 16428 | 46 / 435 | 28 / 324 | 73 / 351 |
| 2000 agents | 300 / 750 | 909 / 1682 | 153 / 534 | timeouts | timeouts | 310 / 731 | 160 / 365 | 472 / 852 |
| 2000, no search | 97 / 1024 | 312 / 28794 | 30 / 535 | 8406 / 29377 | – | 71 / 1040 | 22 / 169 | 51 / 372 |
| 256 burst | 26 / 138 | 115 / 8543 | 13 / 61 | 7313 / 8745 | 2321 / 6020 | 23 / 105 | 21 / 92 | 49 / 175 |

What it suggests, to be checked on the real baseline:

- **Search reads are the most expensive operation.** The head moves several
  times a second, so most searches land on a head whose trigram index is not
  warm and derive it (p50 9 s at 500 agents here). At 2000 agents 1,063
  searches, 1,165 logs and 799 blames timed out at 30 s.
- **Land throughput falls as agents rise** while batches fill to the 64
  limit: every land of a full batch replays onto a head up to 64 lands
  newer, on a stale base, and the batch competes with the reads for the
  same cores. Without search reads more agents land at once and lands wait
  longest: 2,164 timed out at the client's 30 s and were resent under their
  land id. None landed twice; a resent land whose first request was
  cancelled had been dropped from its batch.
- **The indexes fall behind under load.** The warmer runs every 30 s; with
  thousands of agents the path-history index trails the head by hundreds of
  generations and the log-filter index by about a thousand, so path logs
  and blames derive on the request path (the multi-second p99s).
- **Double lands were zero in every run**, with and without land ids. No
  run lost an answer after its commit, so this does not exercise the window
  ADR 0057 closes; the crash and fault tests do.
- **Bytes per land.** About 1.6 to 1.8 KB of logical data per land comes
  from the write path (changeset rows, ref log entry, root tree, generation,
  skiplist and rebase rows) and 1.1 to 2.8 KB from indexes built by reads
  and the warmer; `pg_database_size` grew 5 to 8 KB per land, the rest
  being Postgres's own index and page overhead.

### Capacity of one server in the mixed swarm (ADR 0073, ADR 0074)

Measured 2026-11-01 and 2026-11-02.

One release `leep-server` pinned to 2 vCPU (`taskset -c 0,1`), `leep-swarm`
on the other two (`-c 2,3`), Postgres 16 on the same 4-vCPU host, filesystem
blobs, a fresh database per run, `--meta-pool-size 32`, `RUST_LOG=warn`.
Swarm: `--think-ms 2000 --reads 4 --stale 4 --files 2 --ramp 60
--duration 300` with the default read mix (`log=3,files=3,blame=1,search=1,
diff=2`). Each run waited for the load average to fall below 1.5 first,
except where noted. Criteria: lands at least 90% of offered, land p99 at
most 5 s, sync, files and diff p99 at most 500 ms, log p99 at most 2 s,
blame and search p99 at most 3 s, history-index lag p50 at most 64 and max
at most 512 generations.

#### How 2,000 agents collapsed, and what fixed each stage

| Build and mode | lands/s | create p50 | log p99 | blame p50 | history lag p50 / max |
|---|---|---|---|---|---|
| `--indexing local` (default) | 52.1 | 28 ms | 30 s (6,263 timeouts) | 24 s (4,719 timeouts) | 2,554 / 3,841 |
| `--indexing lease`, no header | 47.0 | 1.6 s | 3.7 s (9,304 408s) | mostly "indexing" answers | 3,637 / 3,664 |
| + skiplist pre-check and index lane (ADR 0073) | 46.4 | 3.4 s | 23.6 s (790 408s) | 15.9 s | 626 / 1,088 |
| + blame and filtered-log permits (ADR 0074), `stale-ok` | 56.4 | 3.6 s | 10.9 s | shed (6,823) | 3,862 / 3,975 |

- **Local mode.** Every blame and path log derived the missing history
  inline under the warmer's derive lock, timed out at 30 s and threw the
  staged work away. The warmer spent most of its time waiting for the lock.
- **Lease mode before ADR 0073.** Once the index was a few hundred
  changesets behind, every bounded query walked its whole budget, two serial
  round trips per changeset on a linear tip. That filled the shared pool.
  The lease-holding warmer drew on the same pool, so one history pass ran
  326 s and derived about 350 changesets while about 13,500 landed.
- **After ADR 0073.** The warmer keeps pace (13,905 of 14,580 lands
  indexed) and lag stays bounded. The server is then CPU- and pool-bound,
  with blame and path log holding most connections.
- **After ADR 0074.** Shedding works, but at 2,000 agents the basic
  operations alone saturate two cores: upload, create, files, sync and
  diff, about 440 requests a second. Lag regrows, because the warmer now
  loses on CPU.

#### Agents per server

Build with ADR 0073 and ADR 0074, `--indexing lease`, `--request-timeout
25s`, swarm sending `Leep-Indexing: stale-ok`:

| Agents | lands/s (per agent) | land p99 | create p99 | log p99 | blame p99 | lag p50 / max | blame shed | criteria |
|---|---|---|---|---|---|---|---|---|
| 250 | 20.5 (0.082) | 143 ms | 27 ms | 17 ms | 47 ms | 2 / 11 | 0.5% | pass |
| 500 | 41.2 (0.082) | 66 ms | 23 ms | 28 ms | 84 ms | 6 / 17 | 3% | pass |
| 1,000 | 77.5 (0.078) | 690 ms | 109 ms | 305 ms | 606 ms | 35 / 149 | 48% | pass |
| 2,000 | 56.4 (0.028) | 41 s | 5.7 s | 10.9 s | shed | 3,862 / 3,975 | 99% | fail |

The 1,000-agent run started at load 3.6 and the 2,000-agent one at 4.7.
No run lost or doubled a land.

With the cross-request skiplist cache and blames kept at the head, and
the same configuration:

| Agents | lands/s | land p99 | create p99 | log p99 | blame p50 / p99 | blames served / shed | lag p50 / max |
|---|---|---|---|---|---|---|---|
| 1,000, before | 77.5 | 690 ms | 109 ms | 305 ms | 49 / 606 ms | 4,831 / 4,443 | 35 / 149 |
| 1,000, with the cache | 78.5 | 434 ms | 85 ms | 182 ms | 22 / 145 ms | 7,463 / 1,903 | 31 / 103 |
| 2,000, with the cache | 54.9 | 59 s | 4.4 s | 8.4 s | shed | 366 / 6,352 | 3,853 / 3,876 |

The 2,000-agent run still fails: upload, create, files, sync and diff
saturate two cores on their own.

**Where a blame's time went.** One cold blame on a 4,100-changeset history,
with the server idle, cost about 27 ms of CPU: 14.5 ms in the server and
12.9 ms in Postgres. Wall time was about the same as CPU, and about 85% of
it was per-query overhead. Line diffs were about 1%. A cold blame made 25 to
119 queries, and 56% to 69% of them read one skiplist row each while the
walk stepped from one changer of the file to the next. Nothing cached those
rows across requests.

Metadata calls per blame, before and after the cache:

| Case | Before | After |
|---|---|---|
| A file's first blame | 117 to 122 | 85 to 105 |
| Blame at a new head, 40 lands later | 77.6 | 8.7 |
| The same blame again | 68.3 | 2.0 |

Sizing from these runs:
- **Swarm agents.** About 500 swarm agents per vCPU (about 220 requests a
  second, about 40 lands a second) with blame partly shed. About 250 per
  vCPU if every blame must be answered.
- **Real agents.** A swarm agent's requests are lighter than a real
  coding agent's (2 small files, a small repository, tiny blobs) but far
  more frequent: a cycle of about 12 s against minutes. A real agent likely
  puts 5 to 20 times less load on the server, so one vCPU likely serves
  several thousand of them.
- **Re-measuring.** Both numbers are order-of-magnitude and should be
  re-measured on a 4 to 8 vCPU server with the load average below the core
  count at the start.

#### Not yet validated

- **Long histories.** The swarm histories hold a few thousand changesets;
  the target holds millions.

- **Several servers.** Several stateless servers sharing Postgres and the
  blob store should scale reads and creates, but only one server has been
  measured. Lease handoff under load is also unmeasured. Measuring them
  needs a host with at least 8 vCPU (two servers of 2 vCPU, Postgres and
  the swarm).
- **One ref's land leader.** About 220 lands a second per ref on 2 vCPU
  (`leep-land-bench`, 1,024 agents). At one land per agent every ten
  minutes, 100,000 agents is about 170 lands a second, within it.
- **History-tree derivation.** It is serial along a linear chain, at about
  1 ms per changeset, so about 1,000 changesets a second per chain.
- **The ref log and Postgres writes.** The ref log's global sequence and
  Postgres write volume (about 10 KB per land) come next.

#### Extending blames in the warmer (experiment, not merged)

An experimental build had the index warmer extend cached blames for the
files each landed changeset wrote, with a walk cut to 8 changers. In this
swarm it did not help:

| Run | blame shed | blame p99 | history lag p50 / max | log p99 |
|---|---|---|---|---|
| 1,000 agents, off | 4,443 | 606 ms | 35 / 149 | 305 ms |
| 1,000 agents, on | 5,176 | 738 ms | 128 / 623 | 969 ms |

- **What it did.** 3,158 of its attempts ended too far from any cached
  blame and only 28 rows were written, yet the pass took 124 s in 300 s.
  That CPU came out of history warming.
- **Why.** Swarm blames are spread over thousands of distinct files and
  half of them are shed, so almost no file has a cached blame near its new
  changes.
- **Decision.** It was not merged. It is worth trying again only with a
  demand-driven seeding rule (files blamed or read recently) and a CPU
  priority between warm groups, history first. ADR 0083 did that: see
  "Blames kept current as changes land" below.

### Long blames past the request timeout (ADR 0078)

On a 1M-changeset linear history, a cold blame of a file with about 10,000
changers took about 61 s against a 25 s `--request-timeout`. Every retry
started again from nothing and timed out again. Blames now run detached,
and requests for the same blame join them, and long replays cache a
checkpoint every 256 versions.

Local Postgres 16 (unix socket), filesystem blobs, release build:
`crates/leep-server/tests/blame_past_timeout.rs` (ignored; see its header).
The hot file has 3,000 versions (1,000 to 2,500 lines) in a 12,000-changeset
linear history, with 3 changesets of other files between its versions, and
the history index already derived. Two runs:

| Measure | Run 1 | Run 2 |
|---|---|---|
| Cold blame, new process | 618 ms | 549 ms |
| Cold blame again, new process, Postgres warm | 565 ms | 539 ms |
| Cached blame | 35 ms | 30 ms |
| Rows written by one blame | 12 (773 KB): 11 checkpoints and the answer | same |
| Process killed after 5 checkpoints; new process resumes | 430 ms | 421 ms |
| Request timeout at 40% of cold, retried at once | 408, 408, 200: answered after 571 ms | 408, 408, 200: 525 ms |

- **Retry after a timeout.** The retries join the blame that is still
  running, and the answer comes at about the cold time. Before this
  change every attempt took the full cold time and ran into the timeout.
  Scaled to the 1M case (61 s against 25 s), the third attempt should
  get the answer after about 61 s, instead of no attempt ever getting it.
- **Resume from checkpoints.** A new process starts from the newest
  checkpoint, so it walks and replays only the versions above it. That
  saved about a quarter of the time here. The fixed costs (the tip's
  lookup, the index root, cold skiplist caches, the changeset summaries)
  and the walk above the checkpoint are paid again.
- **Rows.** One row per 256 versions, each the size of one blame: about
  64 KB here at 1,000 to 2,500 lines.

### Blames kept current as changes land (ADR 0083)

**Where a cold blame of a hot file goes.** `leep-history-gen --until
200000 --hot-files 2` (otherwise the defaults of "One million changesets
of history": 20,000 `src` files, one to three edits a changeset, 5% of
edits to a hot file) on local Postgres 16 (TCP, `shared_buffers=1GB`, the
whole 0.5 GB database in its buffers), filesystem blobs repacked after
each 100,000, the history index derived (280 s). `hot/h0` has about 8,200
versions over 200,000 generations, 399 lines. Cold blame through
`cold_queries query ... blame hot/h0` (a new process, the page cache
dropped, cached blames deleted), with timers around the walk and the
replay (not committed); `perf` does not run on this host's kernel.

| | `hot/h0` | `hot/h1` |
|---|---|---|
| Cold blame | 4.6-5.3 s | 4.0 s |
| Walk (`blame_graph`) | 3.2-3.9 s | 3.2 s |
| Replay (`replay_graph`) | 0.74-0.76 s | 0.71 s |
| of it: line diffs (8 threads) | 0.31 s | 0.33 s |
| of it: waiting on blob reads beyond the diffs | 0.34 s | 0.27 s |
| of it: applying diffs, checkpoint writes | 0.08 s | 0.09 s |
| Process CPU (user + sys) | 3.5 + 3.3 s | |

- **The walk is three quarters of it**, about 0.45 ms a version: per
  change an index entry, a skiplist, a `last_merge-v1` row and a
  generation (batched over 64 stretches: 2,315, 2,230, 1,879 and 1,225
  calls), the root tree row and two tree nodes of the parent for the
  file lookup (16,300 blob reads), and the cached-blame probes (160
  calls). Each step needs the one before, so it is round trips in a row
  even when batched.
- **The replay is 0.09 ms a version.** The blob reads include every
  version's delta chain, decoded through the pack reader's shared cache,
  and add 0.3 s beyond the diffs that run beside them. Sharing decoded
  delta bases within a replay window would save at most that, under 10%
  of the blame here, so it was not done.
- **Not the 61 s of the 1M box.** Here Postgres holds the database in its
  buffers and the disk is local; there the database was 4.2 GB against
  1 GB of buffers, after a page-cache drop, and the walk's thousands of
  dependent reads went to disk. What scales is the walk, per version.

**What changed.** A blame no longer has to be cold to be slow: on hot
history every land changes the hot files, and before this change the next
blame of one walked and diffed every change since the last cached one.
Now the server tracks the files it answered blames for, and a loop beside
the index warmers extends each one's cached blame to every land that
writes it, with one diff and no walk; a request at a new head finds the
newest changer's row on its first step.

Same store and server (`--indexing local`), `leep-history-gen
--ref-every 1` landing on `main` (one ref log entry and ref move per
changeset, about 70-110 a second), `hot/h0` blamed at the head over HTTP
first, then again after N changesets (about 4% of which change it):

| | After 2,000 changesets | After 8,000 |
|---|---|---|
| `--warm-blame-paths 0` | 370 ms | 437 ms |
| default (1,024) | 15.6 ms | 19.5 ms |
| rows the warmer wrote | 88 | 295 |
| warmer passes, time in them | 78, 1.74 s | 304, 5.6 s |

The first blame of `hot/h0` on the new server took 3.4 s, as before. The
warmer's passes cost about 0.7-0.9 ms a landed changeset here, mostly
reading each landed changeset; extending a row is one diff of two
versions.

**The swarm.** `leep-swarm` on this branch, 300 agents, 90 s after a 20 s
ramp, `--think-ms 1000 --read-mix log=3,files=3,blame=3,search=1,diff=2
--blame-hot 0.5 --hot-fraction 0.1` (half the blames ask for one of the 8
hot files, which one land in five writes), server on CPUs 0-1 and the swarm
on 2-3 of one shared 4-vCPU host (load 2.3-3.1), a fresh database and blob
directory per run, two runs each, alternating:

| | lands/s | land p50 / p99 | blame p50 / p99 | blame shed | history lag p50 / max | warmer |
|---|---|---|---|---|---|---|
| off, run 1 | 45.0 | 25.8 / 160 ms | 7.5 / 234 ms | 927 | 6 / 18 | |
| on, run 1 | 47.3 | 20.1 / 64 ms | 5.1 / 38 ms | 336 | 5 / 13 | 876 rows, 390 passes in 7.2 s, 22 passes shed |
| off, run 2 | 45.4 | 27.5 / 131 ms | 9.1 / 169 ms | 864 | 7 / 15 | |
| on, run 2 | 47.3 | 20.8 / 88 ms | 5.2 / 46 ms | 318 | 4 / 18 | 837 rows, 390 passes in 7.2 s, 20 passes shed |

- **No cost to lands or the index.** Lands per second and the history
  index's lag are the same or better with the warmer on; it runs on the
  shared connections and reads the index only where derived.
- **Blames get cheap.** Blame p99 falls four- to sixfold and a third as
  many blames are shed: a blame of a hot file holds its permit for a few
  reads instead of a walk. 208 files were tracked; one chain broke.
- **What it doesn't show.** One host shared by the server, Postgres and
  the swarm; one land rate; a swarm history of a few thousand changesets.
  A hot-file blame on a deep history (the 1M box) should gain more, as
  each request there walked more.



`leep-swarm` on this branch, release build, a fresh Postgres 16 database
(fsync off) and blob directory per run, everything on one shared 4-vCPU
host (load average 4 to 13 during the runs), generator defaults as above, 60
s measured after a 20 s ramp, one run per configuration. **Local mode**: one
server, `--indexing local`. **Split**: agents talk to one server in
`--indexing off`; a second server in `--indexing lease` holds every index
lease and warms. Header: what the agents send as `Leep-Indexing` with
index-backed reads (none is an old client).

| Run | Lands/s | Lands/s per agent | Land p50 / p99 ms | Stalled | Resends | Lag history p50 / max | Lag log filter p50 / max | Read timeouts (log / blame / search) | Indexing 503s | Inline derivations |
|---|---|---|---|---|---|---|---|---|---|---|
| 500, local | 39.3 | 0.079 | 49 / 2406 | 0 | 0 | 10 / 63 | 10 / 101 | 0 / 0 / 0 | – | – |
| 500, split, no header | 40.0 | 0.080 | 35 / 2126 | 0 | 0 | 7 / 64 | 5 / 64 | 0 / 0 / 0 | 0 | 0 |
| 500, split, retry | 38.9 | 0.078 | 49 / 4393 | 0 | 0 | 12 / 64 | 10 / 41 | 0 / 0 / 0 | 0 | 0 |
| 500, split, stale-ok | 40.8 | 0.082 | 28 / 1650 | 0 | 0 | 9 / 63 | 9 / 63 | 0 / 0 / 0 | 0 | 0 |
| 2000, local | 26.0 | 0.013 | 13306 / 21847 | 143 | 0 | 1011 / 1688 | 1065 / 1742 | 1141 / 794 / 969 | – | – |
| 2000, split, no header | 23.7 | 0.012 | 28638 / 78182 | 594 | 2186 | 0 / 63 | 0 / 63 | 0 / 0 / 0 | 0 | 0 |
| 2000, split, retry | 27.7 | 0.014 | 28212 / 80504 | 411 | 2271 | 0 / 64 | 0 / 63 | 0 / 0 / 0 | 0 | 0 |

Read p50 / p99 ms at 2000 agents: local: log 573 / 1494, blame and search
nearly all timed out; split, no header: log 37 / 1070, blame 56 / 1098,
search 37 / 1193.

What it suggests:

- **The index keeps up with one holder**: lag p50 0 and max 63 or 64
  generations at 2000 agents (the ADR's targets are 64 and 512), against
  1,011 / 1,688 in local mode; no read reached the 30 s timeout, against
  2,904 in local mode. No query derived inline and none answered 503.
- **Lands are now the bottleneck.** With reads fast, agents offer more lands
  than one ref replays (about 25 a second on this host), so lands queue to
  the client's 30 s timeout and are resent under their land id: the split
  runs' land latency and resends are that queue, at about the same
  throughput (23.7 to 27.7 lands/s against 26.0; one run each, so within
  noise). ADR 0056's coordinator and pipelined batches are the next step for
  that.
- **Search is cheap again.** Building a directory's trigram filter read its
  subdirectories' rows one round trip each; with 500 agent directories every
  search on a new head did hundreds. Reading them in one batch took search
  p50 at 500 agents from 1,639 ms to 39 ms in local mode (and from 4,425 ms
  to 36 ms in the split one, whose queries compute missing rows without
  storing them).
- The agents' land rate, about 0.08 a second at 500 agents, is the smoke
  test's, as section 8 of ADR 0058 warns; nothing here measures real fleets.

### On all of Linux (VPS)

`leep-swarm` (#105) against `leep:34c5ea3` on the Linux store (1,484,762
changesets, the same VPS as "All of Linux"). Every run lands on its own ref
created at Linux's `master`, so agents read, sync and blame against the
whole Linux tree and their changes land on top of it. One server, Postgres
on the same host, `--meta-pool-size 32`, warmer every 30 s, generator in a
container on the same host. The VPS has **two cores** shared by the server,
Postgres, the generator and the live server; the load average was 5 to 10
during the runs. Three rounds per configuration, 120 s measured after a
30 s ramp, generator defaults otherwise (2 files of 512 bytes per change,
8 hot files at 2%, `--stale 4`, 30 s request timeout, land ids on). These
numbers are a floor for this hardware, not for Leep.

Medians of three rounds (range):

| Run | Lands/s | Land p50 | Stalled agents | Path-history lag p50 (generations) | Double / lost lands |
|---|---|---|---|---|---|
| 500 agents, 2 s think | 6.0 (2.7–6.8) | 1.6 s (1.6–58 s) | 27 of 500 (24–43) | 936 (110–1,031) | 0 / 0 |
| 2,000 agents, 2 s think | 7.4 (3.8–8.1) | 56 s (30–58 s) | 701 of 2,000 (647–1,533) | 1,522 (930–1,644) | 0 / 0 |
| 256 agents, no think time | 5.0 (3.7–7.4) | 1.8 s (1.5–2.2 s) | 5 of 256 (0–16) | 671 (178–718) | 0 / 0 |

Reads, median of the three rounds' p50s: sync 0.14–0.35 s, files 0.07–0.14
s, diff 0.13–0.28 s, log 0.4–0.8 s, create 0.19–0.28 s, upload 0.08–0.12 s.
Search almost never finished: 2 to 30 searches per run answered (p50 22–29
s) against 328 to 1,301 timeouts. Logs timed out 0 to 1,569 times per run.

- **Reads saturate the server first.** Search over Linux's ~90k files takes
  the CPU the lands need at two cores, and lands queue behind it (2,000
  agents: land p50 56 s, 6,126 to 7,280 lands timed out at 30 s and were
  resent). This bullet first blamed the search index being derived inline
  on heads that were not warm. Measurement corrected that: in "Indexing
  split on one host (E1b)" no query derived anything inline, because
  Linux's search index was already warm, and the cost is running the
  search itself, about 20 to 30 s per search.
- **Index lag is the second cause.** The warmer runs every 30 s and the
  path-history index trailed the head by about 900 to 1,500 generations, so
  path logs and blames derived on the request path. Both are what ADR 0058
  (indexing off the request path, bounded queries, the ref-log tail) is for.
- **No double or lost lands in any run**, through thousands of resends
  under land ids (ADR 0057).
- **Write path per land**: 2.1 to 2.4 KB of logical data; total database
  growth 6.5 to 22 KB per land including rows built by reads.
- The blame errors in the raw output (`blame 404`) are the generator asking
  for files its run has not created yet on this ref; they cost a round trip
  and are not server errors.

#### Warmer every 250 ms (#109)

The same runs against `leep:5403ff9`, which tails the ref log and warms
every 250 ms instead of every 30 s; everything else unchanged.

| Run | Lands/s | Land p50 | Stalled agents | Path-history lag p50 (generations) | Double / lost lands |
|---|---|---|---|---|---|
| 500 agents, 2 s think | 5.9 (2.7–6.7) | 1.8 s (1.3–57 s) | 34 of 500 (7–54) | 771 (39–842) | 0 / 0 |
| 2,000 agents, 2 s think | 7.0 (5.0–9.3) | 59 s (59–60 s) | 352 of 2,000 (280–799) | 1,406 (736–1,647) | 0 / 0 |
| 256 agents, no think time | 5.7 (2.6–8.7) | 1.8 s (1.6–20 s) | 1 of 256 (0–50) | 527 (358–625) | 0 / 0 |

- **Polling more often barely moved the lag** (8% to 21% lower medians,
  inside the run-to-run spread). The warmer now notices a move within
  250 ms, but on two saturated cores it cannot derive as fast as agents
  land, so it falls behind by the same amount. The lag is a derivation
  throughput limit, not a polling delay.
- Throughput, land latency and timeouts are unchanged within noise; search
  still times out hundreds of times per run.
- What helps the lag is taking derivation off the request path entirely
  (ADR 0058 phase 1: one indexer per kind, queries that answer from what is
  indexed instead of deriving inline), so reads stop competing with the
  indexer for the same cores, and running the indexer on its own host. It
  does not help land throughput on this host: E1 and E1b below found that
  search execution, not derivation, is what takes the cores from the lands.

#### Land leader on its own runtime (E1)

Does giving the land leader CPU of its own recover land throughput under
read load? An experiment build (branch `soak/e1-leader-runtime`, `d9f2366`,
not merged) can run every per-ref land leader on a dedicated tokio runtime
of two worker threads (`LEEP_EXP_LEADER_RUNTIME=1`), so batches never share
workers with request handlers. Arms: **shared** (the normal server) and
**own** (the leader's runtime), each with the generator's default read mix
(**reads**) and with search left out of it (**no search**). Same two-core
VPS and Linux store (about 1.48 million changesets) as above, one test
server with `--indexing local`, a fresh server and a fresh ref at Linux's
`master` per run, 2 s think time, 120 s measured after a 30 s ramp, three
rounds with the arm order rotated. First, the ceiling without reads:
`leep-land-bench` on one ref.

Medians of three rounds (range):

| Bench, agents | Shared lands/s | Own runtime lands/s |
|---|---|---|
| `leep-land-bench`, 64 | 75.6 (65.6–76.6) | 70.4 (60.9–76.8) |
| `leep-land-bench`, 256 | 60.8 (54.4–67.2) | 60.9 (60.8–64.0) |

| Swarm, agents | Runtime | Lands/s, reads | Land p50, reads | Lands/s, no search | Land p50, no search |
|---|---|---|---|---|---|
| 500 | shared | 3.1 (2.4–3.6) | 57.6 s (54.8–57.7) | 30.4 (29.5–31.0) | 3.9 s (3.7–4.0) |
| 500 | own | 3.8 (3.3–4.3) | 66.0 s (56.4–72.3) | 28.2 (27.7–28.7) | 5.3 s (4.6–5.3) |
| 2,000 | shared | 1.6 (1.5–2.9) | 79.1 s (74.5–90.3) | 18.8 (17.8–19.0) | 28.2 s (28.1–29.9) |
| 2,000 | own | 2.1 (1.6–2.8) | 79.6 s (76.0–110.7) | 16.0, 18.4 ¹ | 27.6, 30.0 s ¹ |

¹ Two rounds; the third did not complete.

- **The leader's own runtime does not help.** Without reads the two arms
  land 61 to 77 lands/s at 64 agents, and their ranges overlap at both
  agent counts. In the swarm with reads the arms' ranges overlap too, and
  without search the own runtime is slightly lower. Tokio scheduling is not what
  starves the leader: two cores are, and a second runtime adds threads,
  not cores.
- **Leaving search out multiplies lands/s by about ten** (7 to 12 times,
  by arm and agent count), and land p50 falls from about a minute to 4 to
  5 s at 500 agents. Search is what takes the CPU from the lands here.
- **Even without search the swarm is far below the bench's ceiling** (16
  to 31 lands/s against 61 to 77): the other reads (log, blame, files,
  diff, sync) still share the two cores.
- **No double or lost lands in any run.**

#### Indexing split on one host (E1b)

E1's reads arm ran with `--indexing local`, in which a query may derive a
missing index row inline. Was the cost derivation, which ADR 0058's split
moves off the request path? Build `c3dd3a8` (same branch), search on, same
host and settings as E1 with the leader on the shared runtime. **Local**:
one server, `--indexing local`. **Split**: agents talk to a query server in
`--indexing off` and send `stale-ok`; an indexer in `--indexing lease` runs
beside it on the same host. Three rounds per arm.

| Agents | Local lands/s | Split lands/s |
|---|---|---|
| 500 | 1.8 (1.5–2.4) | 1.5 (1.2–3.2) |
| 2,000 | 2.6 (2.2–2.6) | 2.2 (2.1–2.6) |

- **Inline derivations were 0 in every run, local ones included.** Linux's
  search index was already warm, so nothing was left to derive: the cost
  is executing the search, about 20 to 30 s per search over ~90k files,
  not deriving its index. The earlier reading in "On all of Linux (VPS)",
  that search derived the index inline, was wrong; measurement corrected
  it.
- **The split cannot help on one two-core host,** and did not: the arms
  are within each other's spread. It moves indexing to another process,
  and here there is no idle core for that process to use. Its benefit is
  for multi-host deployments, where the indexer and the query servers have
  CPUs of their own.

#### Conflicts per land (E3)

Lands under realistic conflict pressure. The generator (same branch) makes
each change on the head it saw a uniform 0 to 2 minutes earlier (an agent
that synced, worked for minutes, then landed), writes 8 hot files at 2% or
10% of its writes, and after a conflict resolves onto the conflicting head
and lands again, up to 5 times. Leader on its own runtime, search reads on,
`--indexing local`, otherwise as E1. Per logical change it reports
conflicts per landed change, re-lands plus resends per landed change, and
time from the first send to landed. Values are per run.

| Agents, hot share | Conflicts per landed change | (Re-lands + resends) per landed change | Time to landed p50 |
|---|---|---|---|
| 500, 2% | 1.22, 1.27 | 2.4, 3.1 | 56–61 s |
| 500, 10% | 1.39 | 2.7 | 60 s |
| 2,000, 2% | 0.82, 0.91 | 3.6–4.1 | 115 s |
| 2,000, 10% | 0.97, 1.39 | 3.5–6.4 | 71–142 s |
| 5,000 | 0.04–0.24 | 5.8–7.9 (21k–26k resends) | 203–231 s (p99 285–326 s) |
| 2,000, 2%, E1b local | 1.03 | 4.70 | 87 s (p99 150 s) |
| 2,000, 2%, E1b split | 1.49 | 4.73 | 74 s (p99 164 s) |

At 5,000 agents 3,000 to 3,800 of the about 3,700 to 4,100 changes started
landed, and lands per second inside the window were about 0: the box was
saturated.

- **About one conflict per landed change at 500 to 2,000 agents** (0.82 to
  1.49), and 2.4 to 6.4 extra sends per change (re-lands after conflicts
  plus resends after timeouts).
- **5,000 agents still land, slowly:** about 3.5 minutes per change on this
  box. Their few conflicts (0.04 to 0.24) are a symptom, not good news:
  with 6 to 8 sends per change, most sends likely time out queued, so few
  get as far as a replay that could conflict. That is an inference; the
  swarm rerun will confirm it from the `leep_land_lock_wait_seconds`
  histogram.
- **Confounded by search load.** Every run had search reads on, which E1
  showed cost about ten times the land throughput, so these times say as
  much about search as about conflicts. E1b's conflict arms (one run
  each, local and split) fall in the same range.
- **No double or lost lands** in any run, through tens of thousands of
  resends under land ids (ADR 0057).

#### Unreachable changesets (E4)

`leep-server gc --unreachable --dry-run` (ADR 0059, section 8) on the Linux
test store (1,768,076 changesets, 140,882 lands), `--grace 0`, two runs (741 s and 697 s). Logical bytes per land:

| Part | Bytes per land | Where |
|---|---|---|
| Write path (changesets, ref log, refs, `root_tree`, `generation`, `skiplist`, rebase rows) | 2,329 | metadata |
| Reclaimable metadata: unreachable changesets (113) and their `generation`, `root_tree` and `skiplist` rows | 653 | metadata |
| Ref log, if retention were added | +252 | metadata |
| Unreachable tree nodes, upper bound (197,027 nodes, 1.48 GB) | 10,532 | blob store |
| Unreachable file contents | 53 | blob store |

Of the 92 MB of reclaimable metadata, 66 MB is `skiplist` rows. The dry run
also puts index bytes at 46,421 per land, inflated by the imported Linux
history those indexes cover; the swarm measured 2 to 9 KB per land. The
largest kinds in the store, logical: `history-node-v4` 2.81 GB,
`history-tree-v4` 1.93 GB, `skiplist` 1.20 GB, `log-filter` 0.74 GB,
`tree-trigrams` 0.41 GB, `blob-trigrams` 0.26 GB; the database is 13.2 GB
on disk.

Against [ADR 0059](adr/0059-unreachable-changeset-gc.md)'s decision rule
(build phase 2 if reclaimable metadata exceeds about 20% of the logical
growth per land):

- **Metadata alone is below the threshold.** 653 bytes against 2,329 of
  write path plus 2 to 9 KB of index is 6 to 15%, about 9% at 5 KB of
  index. (Against the write path alone it would be 28%, but the rule counts
  all logical growth.)
- **With ref-log retention the reclaimable share is 905 B, 8 to 21%,** so
  the rule is met only at the low end of index growth; the decision waits
  on `--exact-trees`.
- **Tree nodes may dominate.** Their upper bound, 10.5 KB per land, is 16
  times the reclaimable metadata, but it lives in the blob store and only
  `gc --full` frees it. The exact count needs `--exact-trees`, a full mark
  that should not run on the two-core VPS; it is pending on a larger host.
- **Index and skiplist compaction is the bigger lever.** The index kinds
  above and `skiplist` hold most of the store, against 92 MB reclaimable
  by changeset GC.

**Exact trees on a local synthetic store (E4b).** `--exact-trees` now
counts both columns exactly and prints the live tree bytes per land. A
debug build on SQLite with filesystem blobs, `leep-swarm --agents 200
--duration 180 --think-ms 300 --reads 1 --stale 8 --hot-fraction 0.05`
(2,503 lands, 2,502 of them rebased, 821 conflicted changes never landed;
5,827 changesets), then the dry run with `--grace 0`, 18 s bound and 21 s
exact. Logical bytes per land:

| Part | Bytes per land |
|---|---|
| Write path | 1,826 |
| Index rows | 1,752 |
| Reclaimable metadata (2,299 changesets: 1,478 originals, 821 other) | 685 |
| Ref log, if retention were added | +223 |
| Reclaimable tree nodes, exact (equal to the upper bound) | 6,404 |
| Reclaimable file contents, exact | 347 |
| Live tree nodes and contents | 10,730 and 1,059 |

- **Exact equals the upper bound here.** Every swarm land writes fresh
  contents, so nothing an original introduced is shared by unrelated live
  history. Stores with reverts and repeated contents will differ; the
  Linux store still needs the exact run on a host larger than the VPS.
- **Metadata is 19% of metadata growth** (685 of 3,578) **and trees and
  contents are 36% of blob growth** (6,751 of 18,540), 34% combined. The
  scan window still held 1,024 of the 2,502 originals, so a store with
  many more lands than 1,024 per ref reclaims more per land.
- **This is a synthetic, debug-build store with almost every land
  rebased.** It shows the method and the order of magnitude, not a
  production figure. ADR 0059 section 11 says how the 20% rule is judged.

**The gate (pending).** `scripts/unreachable-gc-gate.sh` runs the
measurement ADR 0059 section 11 decided:

- a release build on Postgres, on a host with at least 4 cores;
- once on the swarm store, after at least 10,240 lands per ref, and once
  on a store restored from a sealed backup of the Linux store.

It prints the metadata and combined ratios and whether `gc --full` can be
scheduled under the backup fence. Its results go here.

#### Search admission and cheaper search (E5)

The swarm rerun of [ADR 0060](adr/0060-land-admission-and-read-limits.md),
"Testing": E1's reads arm again, now with the search class (#134) and the
early stop and directory filter cache (#135). Release build of `main` at
`718a96a`, with the server and `leep-swarm` built from it. Same two-core VPS,
Linux store, server flags and generator settings as E1: one server with
`--indexing local`, `--meta-pool-size 32`, warmer every 250 ms, and a fresh
server and a fresh ref at Linux's `master` per run. The generator ran with
2 s think time, 120 s measured after a 30 s ramp, the default read mix, land
ids on and `--database-url`. There were three rounds per arm and agent
count, with the arm order rotated each round.

- **A**, the default: `--read-concurrency search=1` (half of two cores) and
  `--search-pool-permits 8` (a quarter of the pool).
- **B**, limits off: `--read-concurrency search=off --search-pool-permits
  off`. It has #135 but no admission, so against E1's reads arm it shows
  what #135 gives alone.
- **C**, no searches: the read mix without `search`, as in E1's no-search
  arm. This is the ceiling for this build.
- **D**, `--read-concurrency search=2`.

Server and Postgres CPU come from the containers' cgroup `cpu.stat`. Search
counts and times on the server come from `/metrics`, sampled every 5 s. Ref
reads come from a probe that read the run's ref once a second. All three
are taken over the generator's measured window. The window was located by
the generator's database-size queries in `pg_stat_activity`, which bound it.
This sampler worked from round 2 on (and for D at 2,000 in round 1), so the
server-side columns are from two rounds. Everything else, including
lands/s, is from all three rounds. `leep-swarm` sends a shed search once
and does not retry it, so shed counts are requests, not abandoned searches.

Medians of three rounds (range). E1's shared-runtime arms are repeated for
comparison:

| Agents | Arm | Lands/s | Land p50 / p99 | Searches done / shed / timed out | Search p50 / p99 (done) | Server time per search | Ref read p50 / p99 | Server / Postgres CPU (cores) |
|---|---|---|---|---|---|---|---|---|
| 500 | E1 reads | 3.1 (2.4–3.6) | 57.6 s / – | 30 / – / 341 ¹ | 20.6 s / 29.7 s ¹ | – | – | – |
| 500 | E1 no search | 30.4 (29.5–31.0) | 3.9 s / – | – | – | – | – | – |
| 500 | A, `search=1` | 21.3 (17.2–21.4) | 10.9 s (10.4–15.5) / 19.3 s | 19 / 990 / 1 | 4.7 s / 19.1 s | 7.0–8.0 s | 23 ms / 103–109 ms | 0.85–0.88 / 0.65–0.66 |
| 500 | B, off | 2.4 (2.2–2.8) | 74 s (59–88) / 255 s | 87 / 0 / 268 | 19.4 s / 29.5 s | 18–20 s | 98–129 ms / 228–467 ms | 0.83 / 0.95–0.97 |
| 500 | C, no search | 25.7 (24.6–27.7) | 6.5 s (5.3–7.8) / 13.1 s | – | – | – | 17–18 ms / 80–102 ms | 0.85–0.86 / 0.60 |
| 500 | D, `search=2` | 16.1 (14.5–17.7) | 16.7 s (14.7–21.1) / 21.0 s | 31 / 754 / 1 | 6.0 s / 15.7 s | 7.5–7.6 s | 29 ms / 122–128 ms | 0.86 / 0.71 |
| 2,000 | E1 reads | 1.6 (1.5–2.9) | 79.1 s / – | – | – | – | – | – |
| 2,000 | E1 no search | 18.8 (17.8–19.0) | 28.2 s / – | – | – | – | – | – |
| 2,000 | A, `search=1` | 11.8 (11.6–12.2) | 53 s (29–60) / 206 s | 28 / 632 / 1 | 3.5 s / 11.0 s | 4.1–4.8 s | 25–28 ms / 121–124 ms | 0.92–0.95 / 0.59 |
| 2,000 | B, off | 2.0 (1.7–3.3) | 114 s (114–119) / 210 s | 67 / 0 / 853 | 16.2 s / 29.9 s | 14–17 s | 91–127 ms / 413–445 ms | 0.80 / 0.83–0.91 |
| 2,000 | C, no search | 15.9 (14.7–16.0) | 30 s (28–52) / 232 s | – | – | – | 21–25 ms / 108–204 ms | 0.99–1.02 / 0.42–0.46 |
| 2,000 | D, `search=2` | 9.3 (8.6–9.5) | 78 s (51–79) / 202 s | 43 / 467 / 2 | 4.0 s / 13.1 s | 4.5–5.7 s | 29–38 ms / 103–136 ms | 0.90–0.99 / 0.64–0.67 |

¹ E1's first round only (the others were not tabulated).

"Done" and "shed" count inside the window. Timeouts are the generator's
whole-run count at its 30 s client timeout. Server time per search is
`leep_search_duration_seconds` sum over count in the window. Searches shed
inside the window (`leep_read_class_shed_total`): 807–1,053 at 500 agents
and 613–639 at 2,000 for A, and 714–812 and 486–500 for D. Mean
`leep_land_lock_wait_seconds` in the window: at 500 agents A 7.6–12.0 s,
B 27.0–27.5 s, C 4.0–5.4 s, D 13.0–17.0 s; at 2,000 agents 27.7 to 30.2 s
in every arm. No run had a double or lost land: 24 runs, 0 / 0, through
up to 15,300 resends per run.

- **The ADR's criterion is met at both agent counts.** Measured against E1,
  A closes 67% of the gap between the reads and no-search arms at 500
  agents ((21.3 − 3.1) / (30.4 − 3.1)), and 52% in its lowest round. At
  2,000 agents it closes 59% ((11.8 − 1.6) / (18.8 − 1.6)), 58 to 62% by
  round. Against this run's own B and C, A closes 81% and 70%.
- **One permit is right on two cores; two is too many.** D completes about
  twice the searches of A (31 against 19 at 500 agents, 43 against 28 at
  2,000), but lands 24% and 21% less often. D closes 48% and 45% of the E1
  gap, which fails the criterion at both counts. `max(1, cores / 2)` stays
  the right default on this host. The data cannot say whether a larger
  host wants more or less than half its cores.
- **#135 alone gives no land throughput here.** B lands 2.4 and 2.0 times
  a second against E1's 3.1 and 1.6, inside E1's ranges. It does finish
  more searches (46 to 91 per window, against 30 in the E1 round above),
  but most still time out. Whatever #135 saves per search, without
  admission the swarm's offered rate still saturates the host.
- **In B the queue is in Postgres, not the server's CPU.** Server CPU is
  0.8 to 1.0 cores in every arm, and B uses no more of it than A or C. What
  changes is Postgres CPU (0.83 to 0.97 cores in B against 0.42 to 0.71
  elsewhere) and ref reads, at 91 to 129 ms p50 in B against 17 to 38 ms
  elsewhere. That is the pool starvation that
  [research/search-cost.md](research/search-cost.md) measured beside 64
  searches. That this is what holds B's lands back is an inference. The
  arms do not separate `--search-pool-permits` from the class limit.
- **An admitted search still costs seconds, not the research's 0.45 s.**
  A's single permit was busy for the whole window (summed search time is
  93 to 107% of it, since searches straddle its edges), at 7.0 to 8.0 s per search at 500 agents and 4.1 to
  4.8 s at 2,000. One 60 s sample of A at 2,000 agents had 13 searches.
  Over those 60 s the server derived 1,552 `blob-trigrams-v1` and 993
  `tree-trigrams-v1` rows (`leep_derive_total`, which counts rows from
  every caller, the warmer included). *Correction:* this section first
  read 35 of them as the warmer's tree rows, but `leep_index_derived_total`
  counts the heads a search warm derived, not rows, so the sample cannot
  split the rows between searches and the warmer;
  `leep_index_rows_total` now counts the warmer's rows. *Inference,
  confirmed below:* under `--indexing local` each search lands on a head
  a few seconds newer than the indexed one, and derives the trigram rows
  of the files landed since. On a ref that moves 10 to 20 times a second,
  that derivation, not the probe that #135 made cheaper, is most of a
  search; it was serial metadata round trips, not CPU. The same sample
  put `skiplist` derivation at 18.7 s per 60 s. *Correction:* that is
  not a third of a core of CPU, and not on the search path. `skiplist` is
  computed on the write path, in `create_changeset`, and its duration is
  wall time, mostly spent waiting for up to about log2(generation)
  sequential skiplist reads on a cache miss: about 13 ms per create or
  rebase over some 1,400 of them a minute.
- **Admitted search latency is acceptable; most searches are refused.**
  Searches that ran answered in 3.5 to 6.0 s p50 and 11 to 19 s p99, against
  21 s p50 in the E1 round above, where most timed out. But A sheds 96 to
  98% of the swarm's search requests. That is the design: 5 to 8 searches a
  second are offered, and one permit serves 0.14 to 0.22. `LeepReadsShedding`
  (half shed for 15 minutes) would fire through this whole workload, which
  is what the alert is for. *Correction:* firing through a workload that
  works as designed tells an operator nothing, so the alert now also needs
  the permits to complete fewer than 2 searches a minute each, a quarter of
  what they completed here (`docs/RUNBOOKS.md`, LeepReadsShedding).
- **At 2,000 agents the land queue is the next limit.** Lands wait 28 to
  30 s for the lock in every arm, including C without searches, against
  the client's 30 s timeout. 10,300 to 15,300 lands per run are resent.
  This is what ADR 0060's section 2 (admission per ref) addresses. It
  confirms E3's inference that most sends time out queued.
- **Other reads.** Log, diff and file reads stay fast in A, C and D (log
  p50 39 to 78 ms, diff 24 to 71 ms, files 11 to 30 ms) and slow in B (log
  195 to 316 ms, diff 149 to 256 ms). Blame ran 4 to 64 times per run
  (most blames are on files the run had not created yet and answer 404),
  at 0.3 to 0.9 s p50 outside B. Nothing here asks for a default for the
  `blame`, `log_filtered` or `diff_large` classes yet.
- **C is lower than E1's no-search arm** (25.7 against 30.4 at 500 agents,
  15.9 against 18.8 at 2,000). The build, the store (now with more
  history) and this run's samplers differ. Which of them it is was not
  measured.
- **Run cost.** With `--database-url` the generator sums the sizes of
  `changesets` and `derived` before and after the window. On this 13 GB
  store that takes minutes and reads from disk while agents are already
  running, so each run takes about 7 minutes. E1 did the same, so lands/s
  are comparable. Runs that do not need bytes per land can leave out
  `--database-url`.

#### Search rows derived in level batches, in the swarm (E5b)

E5 again, on `main` at `bbd3081`, which derives missing search rows in
batches by tree level, runs one search derivation per tree root at a time,
and warms each index group in a loop of its own (#141; see "Search rows
derived in level batches (after E5)" below). The same scripts as E5, the
same two-core VPS, Linux store, server flags and generator settings, with
the server and `leep-swarm` built in release from `bbd3081`. Arms A
(`search=1`, the default), C (no searches) and D (`search=2`), at 500 and
2,000 agents, three rounds each with the arm order rotated; E5's arm B was
not run. The 5 s metrics sampler also kept `leep_index_rows_total`,
`leep_derive_total` and `leep_query_inline_derive_total`. The window was
located in all 18 runs, so every column is from three rounds.

Medians of three rounds (range); E5's rows are repeated from above:

| Agents | Arm | Run | Lands/s | Land p50 / p99 | Searches done / shed / timed out | Search p50 / p99 (done) | Server time per search | Ref read p50 / p99 | Server / Postgres CPU (cores) |
|---|---|---|---|---|---|---|---|---|---|
| 500 | A, `search=1` | E5 | 21.3 (17.2–21.4) | 10.9 s / 19.3 s | 19 / 990 / 1 | 4.7 s / 19.1 s | 7.0–8.0 s | 23 ms / 103–109 ms | 0.85–0.88 / 0.65–0.66 |
| 500 | A, `search=1` | E5b | 18.4 (18.3–18.9) | 13.6 s (13.3–14.2) / 18.7 s | 21 / 890 / 0 | 4.0 s / 15.9 s | 4.6–5.8 s | 20 ms / 116 ms | 0.88 / 0.64 |
| 500 | C, no search | E5 | 25.7 (24.6–27.7) | 6.5 s / 13.1 s | – | – | – | 17–18 ms / 80–102 ms | 0.85–0.86 / 0.60 |
| 500 | C, no search | E5b | 25.6 (25.1–26.1) | 7.2 s (6.4–7.3) / 16.3 s | – | – | – | 15 ms / 120 ms | 0.80 / 0.56 |
| 500 | D, `search=2` | E5 | 16.1 (14.5–17.7) | 16.7 s / 21.0 s | 31 / 754 / 1 | 6.0 s / 15.7 s | 7.5–7.6 s | 29 ms / 122–128 ms | 0.86 / 0.71 |
| 500 | D, `search=2` | E5b | 13.7 (13.3–13.7) | 21.6 s (21.1–22.0) / 78.7 s | 41 / 651 / 0 | 4.5 s / 13.1 s | 4.9–6.0 s | 26 ms / 107 ms | 0.85 / 0.74 |
| 2,000 | A, `search=1` | E5 | 11.8 (11.6–12.2) | 53 s / 206 s | 28 / 632 / 1 | 3.5 s / 11.0 s | 4.1–4.8 s | 25–28 ms / 121–124 ms | 0.92–0.95 / 0.59 |
| 2,000 | A, `search=1` | E5b | 11.2 (9.5–11.2) | 74 s (55–87) / 211 s | 30 / 543 / 1 | 3.0 s / 14.2 s | 3.3–4.5 s | 23 ms / 140 ms | 0.92 / 0.62 |
| 2,000 | C, no search | E5 | 15.9 (14.7–16.0) | 30 s / 232 s | – | – | – | 21–25 ms / 108–204 ms | 0.99–1.02 / 0.42–0.46 |
| 2,000 | C, no search | E5b | 15.0 (11.7–16.6) | 86 s (29–89) / 211 s | – | – | – | 16 ms / 172 ms | 0.96 / 0.43 |
| 2,000 | D, `search=2` | E5 | 9.3 (8.6–9.5) | 78 s / 202 s | 43 / 467 / 2 | 4.0 s / 13.1 s | 4.5–5.7 s | 29–38 ms / 103–136 ms | 0.90–0.99 / 0.64–0.67 |
| 2,000 | D, `search=2` | E5b | 10.1 (9.6–10.1) | 89 s (76–90) / 210 s | 50 / 468 / 2 | 3.6 s / 11.0 s | 4.1–4.6 s | 30 ms / 134 ms | 0.88 / 0.70 |

Columns are defined as in E5. "Server time per search" is the range over
rounds of `leep_search_duration_seconds` sum over count in the window.
E5b's ref reads are medians of the rounds' probe p50 and p99. Mean
`leep_land_lock_wait_seconds` in the window: at 500 agents A 10.1–11.0 s,
C 4.5–5.2 s, D 17.2–17.9 s; at 2,000 agents 27.5 to 29.0 s in every arm,
with 10,649 to 15,300 lands resent per run. No run had a double or lost
land: 18 runs, 0 / 0.

Index rows in the window, `leep_index_rows_total` by kind (rows the warmer
derived), medians (range):

| Agents | Arm | `blob-trigrams-v1` | `tree-trigrams-v1` | `history-tree-v4` | `log-filter-v1` |
|---|---|---|---|---|---|
| 500 | A | 4,266 (3,916–4,400) | 2,221 (2,046–2,297) | 2,134 (2,044–2,196) | 2,196 (2,044–2,260) |
| 500 | C | 6,156 (6,145–6,383) | 3,214 (3,204–3,333) | 3,066 (3,011–3,075) | 3,075 (3,075–3,192) |
| 500 | D | 2,824 (2,600–3,084) | 1,473 (1,361–1,615) | 1,534 (1,452–1,542) | 1,534 (1,452–1,542) |
| 2,000 | A | 2,340 (1,818–2,582) | 1,378 (1,104–1,513) | 1,288 (956–1,355) | 1,293 (956–1,340) |
| 2,000 | C | 3,530 (2,758–3,704) | 1,943 (1,604–2,094) | 1,667 (1,375–1,805) | 1,765 (1,379–1,852) |
| 2,000 | D | 1,870 (1,812–1,980) | 1,127 (1,108–1,192) | 976 (962–1,008) | 1,034 (965–1,037) |

`leep_derive_total` counts the same trigram rows from every caller. Its
excess over `leep_index_rows_total` in the window was 0 to 248
`blob-trigrams-v1` and 0 to 140 `tree-trigrams-v1` rows per run in A and
D, and 0 to 12 and 0 to 7 in C, which runs no search. Against the
admitted searches that is at most about 8 blob rows and 5 tree rows per
search. `leep_query_inline_derive_total` did not move in any run.

`leep-swarm` does not record the per-search `stats.blob_rows_derived` or
`stats.tree_rows_derived`: it reads only the status of a search answer,
not its body. In their place, after the runs, on the idle test server
(default limits, `bbd3081`), the swarm's query (`agent N`, limit 20) ran
three times for each of 4 values of N, twice on the last run's ref and
once on `main`:

| N | Files considered / scanned | Bytes scanned | Matches | Rows derived (blob / tree) | Time, three runs |
|---|---|---|---|---|---|
| 7 | 32,046 / 380 | 30.0 MB | 0 | 0 / 0 | 3.30, 1.82, 1.88 s |
| 123 | 46,038 / 222 | 23.8 MB | 0 | 0 / 0 | 3.03, 2.05, 2.13 s |
| 1999 | 31,351 / 210 | 16.2 MB | 0 | 0 / 0 | 1.88, 1.47, 1.70 s |
| 4242 | 23,699 / 7 | 0.45 MB | 0 | 0 / 0 | 1.05, 1.08, 1.01 s |

- **The admitted search got cheaper, by about 30% at 500 agents and 10 to
  15% at 2,000, not by the harness's factor of 40.** Server time per
  search fell from 7.0–8.0 s to 4.6–5.8 s in A at 500 agents and from
  7.5–7.6 s to 4.9–6.0 s in D. At 2,000 agents it fell less, from 4.1–4.8
  s to 3.3–4.5 s in A and from 4.5–5.7 s to 4.1–4.6 s in D. Admitted
  searches answered more often (A 21 and 30 per window against 19 and 28,
  D 41 and 50 against 31 and 43). The permits stayed busy the whole window
  (summed search time 91 to 100% of it in A, 1.75 to 2.07 permits in D).
  Shed rates were 95 to 98% in A and 90 to 94% in D, against E5's 96 to
  98% in A.
- **Derivation is no longer in an admitted search.** The warmer derived
  nearly all trigram rows in every arm, about two blob rows and one tree
  row per land, with `history-tree-v4` rows close to the lands in the
  window. At most a few rows per search were derived anywhere else, and
  the idle searches above derived none.
- **What is left is running the search itself.** On the idle server one
  `agent N` search took 1.0 to 3.3 s and scanned up to 380 files and 30
  MB. Its pattern matched nothing: the swarm writes `swarm <run> a<who>
  s<seq>` lines, not `agent N`. So the search does not stop early, and
  every file the trigram filter lets through is read in full. *Inference:*
  under the swarm, CPU and metadata pool contention stretch those 1 to 3 s
  to the 3 to 6 s measured. *Correction to E5:* E5 read derivation as most
  of an admitted search. In E5b derivation is close to zero and an
  admitted search still costs 3 to 6 s, so derivation was at most part of
  E5's 7 to 8 s. E5 did not measure the split.
- **Arm A did not get closer to C.** A lands at 72% of C's rate at 500
  agents (18.4 against 25.6; E5 83%) and 75% at 2,000 (11.2 against 15.0;
  E5 74%). C is within E5's ranges (25.6 against 25.7, 15.0 against 15.9),
  so lands without search did not change. A at 500 agents is inside E5's
  range (17.2–21.4) but its median is 2.9 lands/s lower, and its land p50
  is 13.6 s against 10.9 s. *Inference:* the searches that got cheaper ran
  more often in the same permit, and the work moved from lands to them.
  The runs do not test this.
- **D does not beat A.** D lands less often than A at both counts (13.7
  against 18.4 at 500 agents, 10.1 against 11.2 at 2,000). At 500 agents D
  is below E5's range (13.3–13.7 against 14.5–17.7), with land p99 at 79
  s. At 2,000 it is slightly above E5's range (9.6–10.1 against 8.6–9.5).
- **Against ADR 0060's criterion** (close at least half of E1's gap, 3.1
  to 30.4 lands/s at 500 agents and 1.6 to 18.8 at 2,000): A closes 56% at
  500 agents ((18.4 − 3.1) / 27.3) and 56% at 2,000 ((11.2 − 1.6) / 17.2).
  Its lowest round at 2,000 agents, 9.5, closes 46%. D closes 39% and 49%
  and fails at both counts. The `search` default stays at `max(1, cores /
  2)`, one permit on two cores.
- **At 2,000 agents the land queue is still the limit.** Lands wait 27.5
  to 29.0 s for the lock in every arm, against the client's 30 s timeout,
  as in E5.

#### Land admission in the swarm (E5c)

The swarm with land admission (ADR 0060, section 2) at
`--land-queue-batches` `off`, 3, 4 and 6, on one two-core VPS with
Postgres 16: three rounds per arm, 120 s runs, 2 s think time, a 30 s
client land timeout, batches of up to 64 lands. No run had a double or
lost land, and the `/v1/refs` probe stayed at or under 80 ms throughout.

Ranges over three rounds:

| Agents | `--land-queue-batches` | Lands/s | Mean lock wait | Land timeouts and resends per run | Refused per run |
|---|---|---|---|---|---|
| 500 | `off` | 26.7–37.0 | 2.3–6.4 s | 0 | 0 |
| 500 | 3 | 28.1–35.4 | 2.2–5.0 s | 0 | 1.3k–5.3k |
| 500 | 4 | 28.3–32.2 | 3.8–5.2 s | 0 | 0.2k–1.1k |
| 500 | 6 | 31.6–36.0 | 3.1–4.2 s | 0 | 0 |
| 2,000 | `off` | 14.8–16.5 | 27.3–27.7 s | ~15,000 | 0 |
| 2,000 | 3 | 16.9–18.5 | 7.3–8.0 s | 190–343 | 99k–117k |
| 2,000 | 4 | 17.0–18.6 | 10.6–11.6 s | 240–256 | 87k–89k |
| 2,000 | 6 | 15.3–18.1 | 17.8–20.1 s | 320–532 | 76k–81k |

Mean lock wait is `leep_land_lock_wait_seconds` sum over count. Refused
counts include the clients' own resends of refused lands. At 2,000 agents
with admission `off`, land p50 was 50 s and p99 270 s. The 2,000-agent
arm is bound by the clients' CPU on the one VPS, so it understates what
admission gains.

- **Land admission.** Default `--land-queue-batches 4` (ADR 0060,
  section 2): a land is refused with 503 and `Retry-After` when more than
  four full batches (256 lands) are already queued for its ref. That
  bound is out of reach below about 200 concurrent writers on one ref.
  On the two-core VPS with Postgres and a 30 s client timeout: at 500
  agents throughput is unchanged against `off` and no client times out;
  at 2,000 agents mean lock wait falls from 27 s to 11 s and timeouts
  from about 15,000 to about 250 per 120 s run, at the cost of about 88k
  refusals that clients send again. Clients older than #143 do not resend
  a land after a 503; set `--land-queue-batches off` until they are
  upgraded. Lower `N` for shorter client timeouts and raise it for faster
  servers: `N` batches should take about half the client timeout. The
  2,000-agent figures are bound by the clients' CPU and are a lower bound
  on the benefit.

#### Search rows derived in level batches (after E5)

[research/search-inline-derive.md](research/search-inline-derive.md)
traced E5's seconds per admitted search to the inline derivation of the
trigram rows landed since the indexed head: one directory at a time, a
read of each missing blob row twice, a put per row, so about 5.4
sequential metadata round trips per landed change. Search derivation now
finds the missing directories a level at a time and derives them by
height in batches (one batched read of the files' rows, the missing ones
computed side by side and written with one `put_derived_many`, then the
filters), and one derivation per tree root runs at a time in a process.
The warmer runs each index group in a loop of its own.

Harness: an ignored, uncommitted test in `leep-server`, release build, on
a 4-vCPU container. Memory stores, with a wrapper that adds 5 ms to every
metadata call. A 20,000-file tree (20 × 10 × 100), 6 root files (one of
15,000 lines) and 500 agent directories of 2 files: 21,006 blob rows and
722 filters. Each land changes 2 files of one agent directory (sometimes
a `hot/` file), chained. "Search" searches the new head with nothing
derived since the indexed one; "derive" is `derive_search` alone on a
fresh gap of the same size; "warm per land" derives after every land.

| Gap (lands) | Search before: ms (round trips) | after level batches | after both fixes | Derive before → after, ms | Warm per land before → after, ms |
|---|---|---|---|---|---|
| 1 | 77 (13) | 71 (10) | 67 (10) | 77 → 67 | 106 → 68 |
| 8 | 256 (55) | 71 (10) | 68 (10) | 260 → 69 | 80 → 67 |
| 32 | 866 (195) | 71 (10) | 70 (10) | 855 → 68 | 78 → 68 |
| 128 | 2,992 (697) | 75 (10) | 72 (10) | 2,883 → 72 | 80 → 68 |

A search on an indexed head stays at 13 ms (2 round trips), and CPU per
search at 0.007 to 0.12 s. A cold `derive_search` of the whole tree went
from 33.8 s to 1.6 s. Searching a head 128 lands past the index now
costs what searching one land past it does: the round trips follow the
depth of the changed paths, not the number of lands. A test with a
counting store, `a_gap_of_many_lands_costs_round_trips_per_level`, keeps
that: on a smaller swarm-shaped tree `derive_search` made 13, 199 and 769
round trips at gaps of 1, 32 and 128 before, and 10 at each after
(searching: 17, 201, 769 before, 14 after).

The swarm itself is measured in "Search rows derived in level batches, in
the swarm (E5b)" above.

## Real history: git/git

The benchmarks above use synthetic, mostly linear histories. `git/git` is real
and merge-heavy (82,500 commits, 21,347 of them merges, longest parent
chain 26,484), so it exercises what they do not.

Import, on the Oracle VPS of `docs/DEPLOY.md` (4 Neoverse-N1 cores, 11 GiB,
Postgres 16 with `shared_buffers` 2GB, blobs on a block volume), with the
one-commit-at-a-time importer of before #50: 82,500 commits in 47 minutes
(29 per second, falling from 45 to 31 as commits grow). Result: 238 MB of
metadata and 8.9 GB of blobs (162,500 file contents stored whole), against
322 MB for the same history as a git pack. Storing contents uncompressed is
the largest cost Leep pays against git.

The first path query on that history derives the path-history index for every
changeset, and was the first thing to break: about 180 ms per changeset, so
about four hours before the first `last-change` answered. A probe on the first
3,795 commits (367 merges; a local Postgres 16) put almost all of it in merges: at a
merge, each path that differs between the parents' history trees went through
`maximal`, whose `is_ancestor` checks fell back to the generation-ordered walk
(fetching and decoding every changeset on the way) and cost about 6 ms each.
Merges touching 230 paths took 5 to 8 s.

Two changes fixed it, with byte-identical index rows (same checksum of every
`history-tree-v1` and `history-node-v1` row):

- At a two-parent merge, a path's set at the merge base settles it: if one
  parent's set equals the base's, nothing behind that parent changed the path
  since the base, so the other parent's set is the answer. Only paths changed
  on both sides still need `maximal`. Test builds cross-check every shortcut
  against `maximal`.
- `Repo` keeps the parents and generation of changesets it has walked in a
  bounded in-memory cache (about 2 x 262,144 entries). Both are immutable, so
  entries never go stale, and walks stop making a round trip per step.

| Deriving the index for the first 3,795 commits of git/git | Time |
|---|---|
| Before | 270 s |
| Merge-base shortcut alone, using the first-parent common ancestor | 254 s |
| Merge-base shortcut with the true merge base | 101 s |
| Plus the ancestry cache | 24 s |

What remains is about 4.6 ms per changeset of node reads and writes, one
metadata round trip each, plus octopus merges, which still take `maximal`.

**Index size.** On the full history the v1 index was 174,978 node rows
averaging 36 KB (largest 139 KB): 6.1 GB of node bytes and 3.5 GB in Postgres,
against 328 MB for the git repository. Directory nodes keep deleted entries,
and the root of git/git holds hundreds, so almost every commit wrote another
36 KB root node. ADR 0027 stores nodes of more than 64 entries as chunks of
about 32 entries, so a change rewrites one chunk and a short chunk list. On the
first 3,795 commits (local Postgres 16, release builds, a shared 4-core machine
under load from other jobs, the index derived from scratch three times each):

| Index for the first 3,795 commits | Node rows | Node bytes | Cold `last-change` | Server CPU |
|---|---|---|---|---|
| `history-node-v1` (whole nodes) | 5,224 | 45.2 MB | 58.7 / 30.7 / 35.0 s | 14.6 / 13.5 / 14.9 s |
| `history-node-v2` (chunked) | 11,725 | 13.0 MB | 34.1 / 34.2 / 38.3 s | 13.4 / 13.7 / 14.6 s |
| `history-node-v3` (chunked, patched), later on a quieter machine | 11,733 | 3.70 MB | 15.7 / 16.0 / 16.0 s (v2: 18.5 / 19.4 / 18.5 s) | 9.2 / 9.4 / 9.4 s (v2: 9.6 to 9.8 s) |

Derivation costs the same; wall times vary with the machine's load. The 4,160
chunk lists average 496 bytes and the 7,565 whole nodes and chunks 1.4 KB.
Answers are byte-identical: `/v1/log` and `/v1/last-change` bodies from a v1
and a v2 server on one database agreed for 51 paths (files, directories,
deleted and re-created paths, and paths that never existed). The prefix's
directories are narrow compared with later git/git, so the full history
should shrink by more than this factor of 3.5.

**Patched rows (ADR 0037).** The v2 bytes on that slice were 55% changeset
ids, 24% entry names and 16% chunk lists. The 222,540 ids stored were only
3,792 distinct ones: each new version of a chunk repeated its unchanged
entries. What per-row compression and the alternatives achieve on those rows:

| v2 rows of the 3,795-commit slice (13.0 MB) | Bytes | Smaller by |
|---|---|---|
| Postgres pglz, as stored (only rows over about 2 KB are compressed) | 11.2 MB | 1.16x |
| zstd per row, level 3 / 19 | 9.30 / 9.15 MB | 1.40x / 1.42x |
| Per-row id table and front-coded names | 9.79 MB | 1.33x |
| zstd with a 110 KB dictionary trained on all rows | 2.52 MB | 5.2x |
| The same, trained on the older half, on the newer half | | 2.0x |
| Patches on keyframes (v3) | 3.70 MB | 3.5x |

The dictionary's figure comes from the slice's own changeset ids sitting in
the dictionary; on rows it has not seen it falls to 2x and keeps falling as
history moves on. v3 stores each changed node, chunk or list as a patch on an
earlier whole version. It holds 942 keyframe nodes and chunks (1.05 MB),
1,024 keyframe lists (0.42 MB), 6,631 patches averaging 255 bytes and 3,136
list patches averaging 173 bytes. The threshold for starting a new keyframe
was chosen on this slice:

| Patch kept while | Node bytes |
|---|---|
| at most 1/2 / 1/3 / 1/4 / 1/8 of the whole row | 4.83 / 3.95 / 3.88 / 5.36 MB |
| `patch² <= C × whole`, C = 64 / 96 / 128 / 200 / 300 | 3.71 / 3.60 / 3.62 / 3.98 / 4.54 MB |
| C = 128, lists never patched | 4.80 MB |
| C = 128, list patches naming the next chunk (as shipped) | 3.70 MB |

In Postgres the node rows, copied into their own table with their primary
key, took 14.5 MB for v2 (12 MB heap, 1.4 MB TOAST, 0.9 MB index) and 5.8 MB
for v3 (4.6 MB, 0.1 MB, 0.9 MB). Deriving from scratch got faster, because
the rows of a node now go in one write; the warmer took 15.1 s. Three
derivations, and the warmer's, wrote byte-identical rows (same checksum of
every row), and `verify --full` recomputed all 11,733 and found them equal.

Queries on a scratch copy of the slice, release builds, a v2 and a v3 server
in turn on one database (each holding its own index), `--warm-interval 0`.
"Cold" is the first request to a freshly started server, the median of 5
starts (15 for single lookups); "warm" the median of as many repeats; blame
rows were deleted before each cold blame. Bodies for 50 paths (`last-change`,
`log path=… limit=1000` and `blame` each, 150 responses) were byte-identical.

| Query | v2 cold / warm | v3 cold / warm |
|---|---|---|
| `last-change Makefile` | 5.5 / 1.4 ms | 5.4 / 1.3 ms |
| `last-change COPYING` | 4.8 / 1.3 ms | 5.1 / 1.3 ms |
| `last-change` of a path that never existed | 3.5 / 0.9 ms | 3.8 / 1.0 ms |
| `last-change Documentation/git-pull.txt` | 5.0 / 1.3 ms | 5.6 / 1.6 ms |
| `log path=Makefile limit=50` | 61 / 24 ms | 57 / 20 ms |
| `log path=Documentation limit=1000` | 604 / 306 ms | 602 / 319 ms |
| `blame Makefile` | 520 / 14 ms | 503 / 15 ms |
| `blame COPYING` | 13.8 / 1.9 ms | 13.0 / 1.9 ms |

Path logs and blame, which make many lookups, are unchanged. A single lookup
on a fresh server can read one more row, the keyframe of the newest chunk
list when the name lies in a chunk that list patch does not set: up to
0.6 ms. A name that changed recently is answered from the patches alone.

### Warming instead of deriving on first query

With ADR 0028 every server derives the path-history and search indexes of
moved ref heads in the background. On the same 3,795-commit slice, with all
history and search rows removed first, a server started with the default
`--warm-interval 30s` had the path-history index for every changeset and the
search index of `main` after 22 s, starting at launch. A `last-change` sent 3 s
after launch waited 19 s for the warmer's lock instead of deriving the range a
second time. Afterwards `last-change` answered in 3 ms, a search in 0.18 s and
a blame of a rarely changed file in 9 ms. On the full git/git history the same
first query took 69 minutes inside one request; with warming that work happens
after an import or restart without anyone waiting on it.

### Log without a path

`log` without a path walks every ancestor. It used to read one changeset, then
each new parent's generation, then the root tree, one round trip each. ADR 0030
reads ahead in batches of up to 256 (changesets, generations, root trees and
skiplists, four queries issued together), guessing the next changesets from
parents and skiplist entries, so a long chain is read a window per round trip.
Same 3,795-commit slice on a scratch copy of the database, local Postgres 16
over a Unix socket, release builds, `--warm-interval 0`, each limit on a freshly
started server (so the first request also fills the ancestry cache), then the
median of five more; statements counted with `log_statement = all`:

| `GET /v1/log/{head}` | Before: first / median | After: first / median | Statements, first request |
|---|---|---|---|
| `limit=100` | 38 ms / 27 ms | 21 ms / 7.3 ms | 307 -> 27 |
| `limit=3795` (whole slice, 4.7 MB of JSON) | 1.42 s / 0.93 s | 0.15 s / 0.10 s | 11,385 -> 84 |
| `author=nobody&limit=10` (scans all) | 0.89 s / 0.46 s | 0.09 s / 0.07 s | |
| `author=Junio&limit=1000` | 0.34 s / 0.33 s | 0.08 s / 0.08 s | |

Before, the first request made exactly three statements per entry (changeset,
parent generation, root tree) and later ones two; after, the whole slice takes
84 batched statements and 100 entries take 27, most of them in the first rounds
while the skiplists double the known window. On the full git/git history (below) `log limit 10000` went from 3.6 s to
0.64 s.

Path logs (`log --path`) were unchanged by this (they read ahead since; see "Path
logs of busy files" below): each changeset the path walk yields is
found in the index at the previous one's parents, so batches would hold one
changeset. Reading those with the batched calls was tried and was slower
(`path=Documentation`, 711 entries: 0.27 s before, 0.35 s with batches of one). What
helped instead was taking the reads off the walk's path ("Summary log entries
and batched path logs" below).

The in-memory benchmark rows above go the other way: there a read costs well
under a microsecond, so the read-ahead's bookkeeping (a map of known ids, a
heap of guesses, decoding a skiplist per changeset) and its extra skiplist
reads make the walk 2 to 4 times slower, 3 to 4 us per changeset. Against about
0.1 ms per Postgres round trip saved per changeset, that is the right trade
for any real backend.

### Short logs in fewer round trips (ADR 0082)

What one agent waits for on `leep log -n 100`. 100,000 changesets of linear
history from `leep-history-gen` (default tree, 52 changesets a second on a
shared box), local Postgres 16 over TCP on loopback (`shared_buffers=1GB`),
filesystem blobs, release builds of main (#254) and of this change, server
with `--warm-interval 0`, on a 4-vCPU sandbox shared with another build
(load average 1.5 to 3). Server times are curl's `time_total` for
`GET /v1/log/{head}?limit=100`; "first" is the first request to a freshly
started server, three starts each; "repeat" the median of seven more.
Store calls come from the new `Server-Timing` header; Postgres
transactions from `pg_stat_database.xact_commit` around one request.

| | Before | After |
|---|---|---|
| Server, first request | 24, 30, 42 ms | 25, 19, 64 ms |
| Server, first request: store calls / rounds | | 22 / 7 |
| Server, repeat | 9.7, 12.6, 12.5 ms | 4.5, 4.5, 5.4 ms |
| Server, repeat: store calls / rounds | about 22 / 7 | 1 / 1 |
| Server, repeat: Postgres transactions | 27, 32, 27 | 3, 3, 3 |
| Server, `limit=10000` repeat | 0.27-0.30 s | 0.13-0.19 s |

End to end, `leep` processes timed from Python (median of 21; starting
`/bin/true` costs 1.7 ms the same way), two rounds:

| | Before | After |
|---|---|---|
| `leep log -n 100`, no working copy (target ref) | 19.9, 19.0 ms | 11.6, 14.7 ms |
| `leep log -n 100 --oneline main` | 18.7, 17.3 ms | 9.5, 12.7 ms |
| `leep log -n 100 <id>` | 17.0, 17.2 ms | 11.0, 12.6 ms |
| `leep --json show <id>`, shown before | 6.8, 6.7 ms | 4.8, 5.7 ms |
| `leep log -n 100` on a server just started | 40-53 ms | 33-75 ms |
| requests per `leep log -n 100 main` | 2 | 1 |
| `git log -n 100`, same shape of history | 6.5, 6.1 ms | |

Where the time went, from `Server-Timing` on the new server:

- **Repeat:** the walk is one read of 100 changesets, 1.8-2.4 ms of the
  2.0-3.1 ms walk (rows, decoding and the id check); encoding 0.2-0.3 ms.
  Before, the read-ahead knew only the generations it had seen, so every
  request learned its window again along the skiplists, 7 rounds.
- **First request to a fresh server:** 16-58 ms of store time in 7 rounds.
  The same server's first log of another stretch (`main~30000`, pool
  connections open, caches cold) took 11-21 ms, so about 10-15 ms of the
  first request is opening Postgres connections, and the rest is 2-3 ms a
  round on rows not in the cache. The new code does not change this;
  keeping pool connections open from the start would.
- **Client:** `leep --version` takes 3.2 ms and `leep log -n 1` against a
  warm server 8.1 ms; `leep log -n 100` 12 ms. Against the new server, the
  old CLI's log of an id took about as long as the new one's: the end to end
  gain is the server's, plus one request (2-3 ms) for a log or show of a
  name.

Bodies were compared with the old server's, byte for byte: `limit` 1, 100,
300 (at `main~45000`), 5,000 and 10,000, `fields=summary`, and a second page
from a cursor.

### Warm floor of Postgres connections (ADR 0084)

The first requests of a server, with and without its pools' warm floor.
5,000 changesets of linear history from `leep-history-gen` (`--files
2000`), local Postgres 16 over TCP on loopback (`shared_buffers=1GB`),
filesystem blobs, a release build of this change with `--warm-interval 0`
and `--meta-pool-min 0` (the lazy pools of before; the open path is
otherwise the same) or `4` (the default), on a 4-vCPU sandbox shared with
other builds (load average 1.5 to 3). Times are curl's `time_total`; `db` is
the store time from `Server-Timing` (ADR 0082). "Fresh" is the first
request to a server that has just answered `/v1/health`, ten starts each
for `log`, five for a create (`POST /v1/changesets` of an empty changeset
on the head), floors alternating.

| | Floor 0 | Floor 4 |
|---|---|---|
| Connections held after start (pg_stat_activity) | 1 | 10 |
| Start to `/v1/health` | 41-59 ms | 43-85 ms (the floor opens in 17-31 ms) |
| Fresh: first `log/main?limit=100`, median (range) | 18.4 ms (16.1-25.7) | 12.4 ms (9.8-15.8) |
| Fresh: its `db` time, median | 14.8 ms | 7.5 ms |
| Fresh: repeat `log` | 4-8 ms | 4-8 ms |
| Fresh: first create | 11-31 ms | 14-28 ms |
| After 21 idle minutes: connections held | 0 | 10 |
| After 21 idle minutes: first `log` | 18.7, 20.7 ms (`db` 8.2, 9.4) | 6.2, 10.1 ms (`db` 3.2, 4.9) |
| After 21 idle minutes: first create | 18.5, 24.4 ms | 7.6, 10.5 ms |
| After 21 idle minutes: repeat | 4.0-5.5 ms | 5.1-7.3 ms |

- **Fresh `log`:** the walk's 22 store calls run up to 8 at a time over 7
  rounds, so a lazy pool opened about 5 connections inside the request.
  With the floor it opens none; the 7 ms of store time left is rows not yet
  in Postgres's or the server's caches.
- **Fresh create:** no change, within the noise. A create's calls run one
  after another, and the lazy pool already had the connection the open's
  own queries left.
- **Cold backends.** Without the table touch of ADR 0084 (Decision 5) the
  first create was 3-7 ms slower with a floor than without (16-20 ms
  against 11-13 ms, five starts each): sqlx hands idle connections out in
  turn, so each statement met a backend that had not yet loaded the
  catalog entries of its tables (1-2 ms a table, measured in `psql`).
- **After a quiet spell:** four servers (log and create, each floor) were
  warmed with three requests each and left idle; two rounds. sqlx's reaper
  runs every 10 minutes and closes connections idle for 10, so the lazy
  pools were closed at the 20th minute and their next request reopened
  them, while the floors were reopened by sqlx in the background (10
  connections throughout). The caches stayed warm, so here the whole
  difference, 9-14 ms, is connecting.

### Full history with chunked nodes, warming and batched log

The whole of git/git again, on the same VPS, after ADRs 0027 (chunked nodes),
0028 (warming) and 0030 (batched log). All path-history and search rows were
deleted and a server started with `--warm-interval 30s`; nobody sent a query.

| Path-history index, all 82,500 commits | v1, derived by the first query | v2, derived by the warmer | v3 (ADR 0037), derived by the warmer |
|---|---|---|---|
| Time to build | 69 min, inside one request | 41 min, in the background | 44 min, in the background (beside a Linux repack) |
| Node rows | 174,978 | 410,685 | 411,290 |
| Node bytes | 6.1 GB | 796 MB | **157 MB** |
| Whole database | 3.7 GB | 1.0 GB | **483 MB** (`derived` 389 MB) |

ADR 0037's patched rows store 5.1x fewer node bytes than v2 on the full
history, more than the 3.5x of the 3,795-commit slice because the full
history's rows are larger. The database figure is after `repair drop --kind
history-tree-v2` and `VACUUM FULL derived`; of what remains, 157 MB is the
path-history index, 44 MB skiplists, and the rest changesets, mappings and
table overhead.
Queries on v3 (fresh server, repeat; a Linux import was running beside them):
`last-change Makefile` 4.4 ms, `last-change COPYING` 7.4 ms, a path that
never existed 2.7 ms, `log path=Makefile` 50 entries 91 ms, `blame Makefile`
0.36 s, merge-base 5-8 ms: the same as v2 within the noise of the shared
machine.

Queries against a freshly started server on that database (`main` at
generation 26,484), first request and the repeat. A Linux kernel import ran
on the same machine during these runs, so times are somewhat inflated; the two
passes agreed within 20%.

| Query | First | Repeat |
|---|---|---|
| `log` 100 | 75–81 ms | 34–44 ms |
| `log` 10,000 (19.5 MB of JSON) | 0.75–0.77 s | 0.64–0.69 s |
| `last-change Makefile` (changed often) | 6–8 ms | 2.3–2.6 ms |
| `last-change COPYING` (changed rarely) | 9–11 ms | 7.0–7.5 ms |
| `log` of a path that never existed | 2–3 ms | 1.2–1.5 ms |
| `log path=Makefile` 50 | 0.17–0.22 s | 90–94 ms |
| `blame Makefile` (derived once, 6.7 s, then stored) | 0.31–0.35 s | 0.34 s |
| `blame COPYING` | 3–6 ms | 3–5 ms |
| `diff` against 1,000 commits back | 18–65 ms | 11–12 ms |
| `merge-base` with `master~20000` | 2.2 s (3 ms after the fix below) | 0.11–0.14 s |
| `merge-base` with `master~1000` | **70 s** (6 ms after the fix below) | 0.10 s |
| `search strbuf_addf` (limit 100) | 0.29–0.30 s | 0.23–0.25 s |
| `log author=Junio` 100 | 69–82 ms | 85–87 ms |

The cold `merge-base` against an ancestor 1,000 commits back was a bug: the
fast path does not apply on a merge-heavy history, and the reference walk then
followed long-merged topic branches one round trip at a time. The repeat was
fast only because the walk's parents and generations were cached by then.
After the fix ("Merge base" below), the same database on a freshly started
server answers `master~1000` in 6 ms, `master~20000` in 3 ms and the root in
5 ms.

### Many agents landing on one branch: Git, and Leep before and after

Measured 2026-11-02 on one 4-vCPU, 8 GB cloud box (Ubuntu 24.04), each
system given the same four cores. Every agent edits only its own files (no
conflicts, the easy case) and lands as fast as it can on one branch, 20 s of
warm-up and 60 s measured.

- **Git 2.56:** each agent has its own clone, commits and pushes to one local
  bare repository over `file://` (no network or hosting service: Git's best
  case), and on a rejected push runs `git pull --rebase` and pushes again.
- **Leep:** `leep-land-bench --files 2`, server pinned to two cores,
  Postgres 16 and the agents on the other two. "Before" is main at #229, the
  last commit before the scaling work in this file (ADR 0066 onward); "now" is
  main at #246.

| Agents | Git pushes/s | Git rejected pushes | Git p50 / p99 | Leep before, lands/s | Leep before, p50 / p99 | Leep now, lands/s | Leep now, p50 / p99 |
|---|---|---|---|---|---|---|---|
| 16 | 8.4 | 6,380 (14 attempts per accepted push) | 83 ms / 26 s | 405 | 24 / 41 ms | 455 | 20 / 44 ms |
| 64 | 2.5 | 7,985 (34 per push) | 17 s / 75 s | 382 | 104 / 237 ms | 602 | 46 / 125 ms |
| 256 | 1.1 | 8,742 | 39 s / 75 s | stopped: a land answered 503 | | 271 | 232 ms / 1.1 s |

- **Git:** throughput falls as agents are added. Every push races every
  other for the branch, and the losers fetch, rebase and retry, so at 256
  agents about one push a second is accepted while nearly 9,000 are refused.
- **Leep:** the server replays disjoint lands onto the head itself (ADR
  0066), so no agent retries. At 64 agents it lands 240× as many changes a
  second as Git, at 256 agents about 250×.
- **Leep before and after:** "before" refused lands outright at 256 agents.
  At 256 agents the bench's small tree and two cores leave "now" CPU-bound,
  hence fewer lands/s than at 64.

Mixed read and land swarm, 1,000 agents, same box (`--indexing lease`,
`stale-ok`, the configuration of the capacity section):

| | Leep before | Leep now |
|---|---|---|
| lands/s | 81.5 | 81.5 |
| land p99 | 599 ms | 83 ms |
| blame p50 / p99 | 12.5 / 177 ms | 5.1 / 62 ms |
| create p99 | 41 ms | 29 ms |
| log p99 | 61 ms | 48 ms |

Both keep up with the offered rate at 1,000 agents on this box; "now"
answers with a seventh of the land tail. The collapse at 2,000 agents on two
vCPU described above happened with every build; the fixes in ADR 0073 and
0074 keep it from feeding on itself.

For one user reading a local history Git stays faster: see the next section
(`log` 100 in 5 ms against 34–44 ms for Leep over HTTP).

### Against other version control systems

The same history and queries with git (as cloned, and with a
commit-graph), jj 0.46 (`jj git clone`), Sapling (`sl clone --git`), Fossil
(`git fast-export --reencode=yes | fossil import --git`) and Mercurial 6.7
(`hg convert`), each command run twice on the same VPS, repeat times shown.
Leep is the server above, measured over HTTP on loopback, so it includes
JSON encoding and transfer; the others are local command lines and include
process start (about 0.25 s for Mercurial, 0.3 s for Sapling). A dash means
not measured.

| Query, repeat | Leep | git | git + commit-graph | jj | Sapling | Fossil | Mercurial |
|---|---|---|---|---|---|---|---|
| `log` 100 | 34–44 ms | 5 ms | 5 ms | 0.31 s | 0.36 s | 7 ms | 0.28 s |
| `log` 10,000 | 0.64 s | 0.15 s | 0.15 s | 26 s | 2.6 s | — | 2.0 s |
| `last-change Makefile` | 2.5 ms | 5 ms | 4 ms | 23 s | 2.5 s | 66 ms | 0.28 s |
| `last-change COPYING` | 7 ms | 0.35 s | 65 ms | 18 s | 0.56 s | 5 ms | 0.40 s |
| Path that never existed | 1.3 ms | 0.89 s | 50 ms | 19 s | — | 6 ms | 0.44 s |
| `log path=Makefile` 50 | 92 ms | 25 ms | 12 ms | 1.3 s | 2.5 s | 66 ms | 0.30 s |
| `blame Makefile` | 0.34 s | 1.5 s | 1.2 s | 27 s | 21 s | 1.0 s | 6.9 s |
| `blame COPYING` | 4 ms | 0.50 s | 94 ms | 18 s | 0.62 s | 49 ms | 0.35 s |
| `diff` 1,000 back | 11 ms | 24 ms | 24 ms | 31 ms | 0.37 s | — | 0.28 s |
| `merge-base` deep | 4 ms | 0.70 s | 0.11 s | 36 ms | 0.35 s | — | 0.26 s |
| `merge-base` 1,000 back | 4–7 ms | 0.17 s | 27 ms | 24 ms | 0.33 s | — | 0.26 s |
| Search / `grep` | 0.24 s | 0.18 s | 0.18 s | — | — | — | 2.3 s |
| `log author=…` 100 | 86 ms | 0.94 s | 0.89 s | 0.90 s | — | — | 0.29 s |

| Storage and import | Leep | git | jj | Sapling | Fossil | Mercurial |
|---|---|---|---|---|---|---|
| On disk | 483 MB database + 225 MB packed blobs (was 1.0 GB + 8.9 GB loose) | 328 MB | 444 MB | 386 MB | 512 MB | 404 MB |
| Import from git | 47 min (before the pipelined importer, #50) | — | 43 s | 43 s | 72 min | 84 min |

What this shows:

- **Per-path history is where Leep leads.** `last-change` and `log` of a rare
  or missing path answer from the path-history index in milliseconds whatever
  the history's depth; git without a commit-graph scans 0.35–0.9 s for them,
  and jj and Sapling take seconds to tens of seconds. Blame of a hot file is
  3–4x faster than git's once stored, and blame of a rare file is two orders
  of magnitude faster. Author filters are 3x faster than Mercurial and 10x
  faster than the others.
- **Full-history listing is where git leads.** `log` 10,000 is 4x slower than
  git: Leep returns 19.5 MB of JSON over HTTP where git prints a line per
  commit from a memory-mapped pack. Short `log`s pay a round trip and JSON
  encoding that a local command does not.
- **Storage was the largest gap.** Loose, uncompressed blobs made Leep 27x
  larger than git. With packed blobs (ADR 0029, "Packed blobs" below) and
  patched path-history rows (ADR 0037), all of git/git takes 708 MB (483 MB
  database, 225 MB blobs on disk) against git's 328 MB, down from about
  10 GB. That 2.2x buys the per-path index, skiplists and mappings git does
  not keep.
- **Not compared:** Scion. There was no build to run on this machine, and
  published figures from other hardware and other histories are not
  comparable with these.

### Writing changesets

ADR 0031 stores a changeset with one round of batched reads and one write
(changeset, root tree, generation and skiplist rows together, plus the rebase
link or the git mapping), checks the condemnation rows of new tree nodes and
uploaded blobs in batches, and caches skiplists so building a new one does not
read one ancestor's list per level. Same 3,795-commit slice, local Postgres 16
over a Unix socket, release builds, filesystem blobs, `--warm-interval 0`.
Statements were counted with `log_statement = all` on a scratch database;
timings were taken with logging off, on fresh imports made by each version,
two rounds alternating old and new (the machine is shared, so compare within a
round).

| | Before | After |
|---|---|---|
| `leep-git import` of the slice (3,795 commits, 6,850 blobs), two runs | 42.6 s / 38.7 s | 14.1 s / 13.8 s |
| Statements per imported commit | 38.3 | 7.8 |
| Same import of the first 914 commits, SQLite | 8.5 s | 4.4 s |

Per commit, the import made 27.4 single derived reads (12.6 skiplist, 5.4
`blob-condemned-v1`, 5.0 generation, one root tree, one mapping lookup), 3.1
changeset reads and 7.8 writes. It now makes three batched reads, the parent
read, one root tree read, the mapping lookup of the planning walk and two
writes (the changeset with its rows and mapping; the commit's blob claims).
The imported data is byte-identical to the old importer's: same checksum of
every changeset, `root_tree`, `generation`, `skiplist` and mapping row, same
claim keys and the same blobs.

HTTP, driven by a script that per iteration creates a changeset `x` on the
head and a sibling `y` (one existing blob at a new path three directories
deep), lands `x` (a fast-forward) and then `y` (a replay of one changeset onto
`x`). Latency is the median over 100 iterations after 20 warm-up ones, on a
freshly started server; statements are per request, over 20 iterations right
after start ("cold") and over 20 after another 100 ("steady"):

| Request | Statements, before | Statements, after (cold / steady) | p50, before (two rounds) | p50, after |
|---|---|---|---|---|
| `POST /v1/changesets` | 34 | 11.7 / 7.4 | 13.4 / 9.4 ms | 5.1 / 4.1 ms |
| `POST /v1/land`, replaying one changeset | 50 | 26.6 / 22.4 | 17.4 / 12.8 ms | 9.0 / 7.5 ms |
| `POST /v1/land`, fast-forward | 9 | 8.1 / 8 | 2.9 / 2.3 ms | 2.5 / 2.2 ms |

A create used to make 27 single derived reads, three changeset reads and four
writes. Now, at steady state, it makes two batched condemnation reads (the
contents, then the new tree nodes), one batched parent read, the first
parent's root tree, the one write, and two or three skiplist reads for the
chain entries deep enough that the server has not seen them yet. A server
that has just started reads more of those (about log2 of the history, as
every create did before) until it has worked through that stretch. The fast
land is the ref CAS (five statements, unchanged by design) and three reads.
The replaying land still reads its merge base, tree merge and landed-copy scan
one row at a time; those are reads outside the write path.

The first import with batched claims failed with `deadlock detected`: commits
uploaded ahead of the writer wrote claim batches that shared blobs in
different orders. Batched statements now insert in `(kind, key)` order (ADR
0031); a test races overlapping batches on every backend.

### Importer memory

The import of all of Linux grew to about 8.5 GB and was restarted by a
guard, while its own maps (blobs by git id, commits imported this run)
stay well under 1 GB. Profiled with heaptrack and `/proc/<pid>/status`
sampled every 2 s on two local imports (SQLite metadata, filesystem blobs,
4 vCPU sandbox):

- **Whole commits buffered.** A commit's new blobs were all read into memory
  before any was uploaded, and 16 commits run ahead. Linux's first commit
  adds 187 MB in 17,118 files; heaptrack's peak heap was 222 MB, almost all
  of it that buffer. Blobs are now read and uploaded in 8 MB slices.
- **Allocator retention.** glibc keeps freed memory in per-thread arenas (up
  to eight per CPU), and the importer frees blob buffers on other threads
  than the ones that read them. After the slices, heap peaked at 59 MB but
  anonymous memory still reached 243 MB and kept growing; with two arenas it
  ended at 78 MB, and the import ran faster. `leep-git` now restarts itself
  with `MALLOC_ARENA_MAX=2` unless it is set.
- **Mapped packs.** gix maps the pack files, and every page read stays
  resident in the process (file-backed, reclaimable, but counted by RSS-based
  guards). Over all of Linux that approaches the whole multi-gigabyte pack.
  The importer now opens a fresh repository handle every 20,000 commits,
  which unmaps what the previous one read.

| | Before | After |
|---|---|---|
| git/git to v1.7.0 (21,205 commits): time, peak RSS, anonymous at the end | 3:16, 165 MB, 97 MB | **2:29, 98 MB, 45 MB** |
| Linux to v2.6.16 (21,109 commits, 76,000 blobs): time, peak RSS | 5:30, 496 MB | **3:56, 212 MB** |
| Linux slice: RSS at 1, 2, 4 min, and at the end (anonymous + file) | 428, 463, 484 MB; 353 + 130 MB | **151, 173, 193 MB; 78 + 73 MB** |

Both importers produced the same head changeset. What still grows with
history is the blob map (about 100 bytes per distinct blob, a few hundred
MB for Linux) and the commit map, both well under 1 GB.

### Merge base

`merge_base` answers one best common ancestor. A merge does not rely on that
choice: in a criss-cross it also finds the others (`merge_bases`, usually
settled by `side_is_clear` with no walk) and conflicts on any path they
resolve differently (ADR 0071).

On all of git/git (82,500 commits) on the VPS, `GET /v1/merge-base` of `main`
and `master~1000` took 70 s on a freshly started server (31 s with the
machine less loaded) and 0.10 s once the process had cached the ancestry it
walked; `main` against `master~20000` took 2.2 s. `master~1000` is an
ancestor of `main`, so the answer is `master~1000` itself. git/git merges
everywhere, so the first-parent shortcut never applied and the request fell
to the reference walk, which painted both histories down until no unstale
entry was left. Topic branches merged long ago kept one-sided entries alive
deep into history, every step was one metadata round trip for the parents
and one per new generation, and the candidates were then filtered with
pairwise `is_ancestor` calls, each a one-read-per-step search of its own.

Three changes, with the same answers in every case:

- The best common ancestor is the one with the highest (generation, id), and
  the walk pops changesets in that order with their marks final, so the
  first changeset both sides reach is the answer. The walk stops there (or
  when either side has nothing queued) and the pairwise filter is gone.
  A randomized test checks this against a copy of the old walk on DAGs with
  criss-crosses, octopus merges and unrelated roots, cold and warm, with and
  without batched reads.
- The first-parent common ancestor found by skiplist jumps is a lower bound.
  When it is one of the two inputs, that input is an ancestor of the other
  and is returned without a walk: `main` against `master~1000` is a few
  skiplist reads. Its search stops after 64 reads, since long parallel
  first-parent stretches were read one round trip per step; the walk does
  better on those.
- The walk reads parents and generations through the log walk's batched
  read-ahead (ADR 0030) and keeps them in the ancestry cache. `is_ancestor`
  falls back to the same walk instead of a one-read-per-step search.

On the first 3,795 commits of git/git in a scratch copy of the database
(local Postgres 16 over a Unix socket, release builds, `--warm-interval 0`,
statements counted with `log_statement = all`): a freshly started server per
case, then the same request again. Times are medians of three runs.

| `GET /v1/merge-base` | Before: cold / warm | After: cold / warm | Statements, cold (warm) |
|---|---|---|---|
| head vs `head~1000` | 0.92 s / 8 ms | 6 ms / 3 ms | 7,385 (7) -> 8 (6) |
| head vs root | 1.02 s / 6 ms | 5 ms / 2.5 ms | 7,593 (3) -> 4 (2) |
| head vs a topic merged at `head~841` (an ancestor through a second parent) | 0.95 s / 8 ms | 0.11 s / 11 ms | 7,345 (20) -> 134 (20) |
| parents of the merge at `head~121` | 44 ms / 5 ms | 34 ms / 6 ms | 245 (18) -> 40 (18) |
| parents of the merge at `head~446` | 0.16 s / 20 ms | 27 ms / 14 ms | 1,302 (149) -> 73 (64) |
| parents of a merge whose base is 3,326 commits back | 0.86 s / 25 ms | 0.11 s / 17 ms | 7,017 (186) -> 192 (64) |

Before, a cold request read the whole slice twice over whatever the answer;
on all of git/git that is the 70 s above. After, the two ancestor cases cost
a logarithmic number of reads, and the others a batch per window of the
changesets above the answer. Warm requests still read skiplist rows, which
are not cached in memory. Deriving the path-history index for the slice,
which calls `merge_base` at every merge and `is_ancestor` for paths changed
on both sides, gave byte-identical rows (23.6 s before, 22.3 s after).

The same shapes on a synthetic git-like history in the memory store (16,616
changesets, 6,053 on the first-parent chain, topics forked up to 400 back
and merged, some merging main first), each metadata call delayed by 1 ms
(about 2 ms with tokio's timer); `cargo test -p leep-derive --release --lib
merge_base_cold_cost -- --ignored --nocapture`:

| Pair | Before: cold, reads | After: cold, reads (single + batched) |
|---|---|---|
| head vs `head~1000` | 92 s, 43,013 | 18 ms, 8 + 0 |
| head vs root | 71 s, 33,171 | 19 ms, 9 + 0 |
| head vs a topic merged ~1,000 back | 16.5 s, 7,635 | 129 ms, 10 + 118 |
| head vs an open topic forked at `head~800` | 13.0 s, 5,980 | 125 ms, 19 + 96 |

Batched reads are issued three at a time (changesets, generations,
skiplists), so 118 of them are about 40 round trips. The in-memory
`merge_base` and `is_ancestor` benchmarks are unchanged (same machine, both
builds: 9-14 us and 5-6 us). `merge_base_on_a_git_like_history_reads_little`
keeps the read counts bounded.

## Packed blobs

`leep-server repack` (ADR 0029) on a copy of the first 3,795 commits of
git/git (a local Postgres 16, filesystem blobs; 4 vCPU Intel Xeon @ 2.10GHz,
15 GB RAM, release build), zstd level 9:

| | Bytes |
|---|---|
| Loose objects (11,735: 6,791 file versions, 4,944 tree nodes) | 91,168,650 |
| Pack | 3,100,053 |
| Index (43.1 bytes per object, ADR 0038) | 505,733 |
| Index before ADR 0038 (96 bytes per object) | 1,126,648 |
| Prototype's pack (ADR 0029), no index | 3.2 MB |
| `git pack-objects` of the same commits | 4.4 MB |

10,795 objects were stored as deltas and 940 whole; the mean delta chain is 12
entries (cap 32). The run took 8.4 s: 3.6 s walking history for bases, 4.6 s
compressing and writing (single-threaded then, two compressions per object to
pick the smaller; compression now runs on every CPU, see "Repack memory and
time"), 0.2 s deleting the loose copies. `verify --full --rehash`
reports the packed copy clean in the same 47 s as the loose one (it is
dominated by checking derived rows).

`get` of 1,000 random objects, one at a time, page cache dropped first
(`cargo run --release -p leep-store --example blob_read_latency -- <dir> 1000
<seed>`; two seeds, which agreed within 5%). "First read" is a fresh store;
"again" reads the same objects from the same store:

| | First read, mean | p50 | p99 | Again, mean |
|---|---|---|---|---|
| Loose | 88 us | 76 us | 240-290 us | 44-55 us |
| Packed | 190 us | 100 us | 0.96-1.1 ms | 35 us |
| Packed, decoded-object cache off | 230 us | 178 us | 0.8 ms | 187 us |

A first read of a packed object decodes its chain (13 frames on average) and
checks each against its hash. The store keeps 64 MiB of decoded objects, so
reading neighbouring versions, or the same object again, skips the chain: with
the cache off, repeated reads cost as much as first ones. The p99 of first
reads is the deepest chains plus loading the index (1.1 MB then) on the first call.
Two implementation choices mattered: one zstd decoder per thread instead of
one per frame (first-read mean 340 us before), and reading the loose file and
the pack in one blocking task (one thread-pool hop per `get`, as for a loose
store).

#### Index size, lookups and memory (ADR 0038)

The compact index (`LEEPIDX2`) against the original 96-byte records
(`LEEPIDX1`). Slice figures come from repacking the same store with each
binary; the pack bytes are identical. The 5-million-object rows come from a
synthetic index: random hashes, 100 to 1,000-byte frames, 15 in 16 objects
deltas
(`cargo run --release -p leep-store --example pack_index_scale -- build
<file> 5000000`, then `-- load <file>` in a fresh process, 1,000,000 random
lookups of present and of absent hashes; two runs agreed within 10%).

| | Before | After |
|---|---|---|
| Slice index (11,735 objects) | 1,126,648 bytes, 96.0 per object | **505,733 bytes, 43.1 per object** (widths 3+2+2+3+1) |
| 5M synthetic index on disk | 96.0 bytes per object | **46.0** |
| Resident memory of a loaded index | 104 bytes per object (decoded to a `Vec`) | **46.0** (file bytes searched in place); an old index read by the new code: 100 |
| Load and check, 5M objects | 10.9 s (one binary search per base) | **1.5 s**; an old index read by the new code: 6.8 s |
| Lookup, 5M objects, present / absent | 1.8 / 2.2 us | **0.9 / 0.8 us** (fanout table, dense hash column); old index, new code: 1.3 / 1.4 us |
| Lookup, 326,731 objects, present / absent | 0.85 / 1.0 us | **0.30 / 0.27 us** |
| `get` of 1,000 random objects on the slice, first read mean / again mean (three seeds) | 161-221 / 33-44 us | 161-204 / 33-35 us; old index, new code: 204-223 / 34-41 us |

`get` latency does not change: decoding the delta chain dominates it, and
the lookup is under 1 us. The index's bytes per object follow the field
widths of each pack: 32 for the hash plus offset (bytes to hold the pack's
length), stored length, base (bytes to hold the object count), logical
length and modification time (bytes to hold the span from the earliest).
Projected for the measured stores below, the 4-byte offsets and 3-byte
bases, stored and logical lengths, and 2- or 3-byte modification times (a
span under 194 days) give 47 to 49 bytes per object:

| Store | Objects | Index before (measured) | Index after (projected) | Share of pack + index, before / after |
|---|---|---|---|---|
| All of git/git | 326,731 | 31.4 MB | 15.4-16.0 MB | 16% / 8-9% |
| Linux, first 669,466 commits (1.24 GB pack) | 4,653,029 | 446.7 MB | 219-228 MB | 26% / 15% |

For the Linux slice, that is also about 260 MB less resident memory per
server process that has the pack open.

Queries through a server over each store (`--warm-interval 0`, derived rows
already present, server started fresh with the page cache dropped; first
request, then the median of five more):

| Query | Loose, first / again | Packed, first / again |
|---|---|---|
| `GET /v1/log/<head>?limit=1000` | 390-393 / 223-264 ms | 396-470 / 245-268 ms |
| `GET /v1/blame/<head>?path=Makefile` | 17-21 / 18-19 ms | 26-35 / 14-15 ms |
| `GET /v1/search/main?q=strbuf_addf` | 35-42 / 20-22 ms | 37 / 17-20 ms |

With indexes derived, these read few blobs, so packing changes them by less
than the run-to-run noise, except a first blame (about +10 ms; it reads
file contents, which now come through delta chains). Deriving indexes from
scratch over a packed store was not measured.

### All of git/git

`leep-server repack --json` on the VPS store of the whole history (82,500
changesets; server stopped, Linux import running beside it), default level 9
and fence:

| | |
|---|---|
| Loose objects before | 326,731, 8.69 GB logical, 8.9 GB on disk |
| Pack | 167 MB (167,467,024 bytes) |
| Index | 31 MB (31,366,264 bytes; about 15.5 MB with ADR 0038's layout, projected above) |
| Blob directory after | 190 MB logical, 225 MB on disk, no loose objects left |
| Stored as deltas / whole | 312,029 / 14,702 |
| Time | 27.4 min: 6.2 walking history, 10.4 writing, 10 fence, 0.7 cleanup |

That is 46x smaller than the loose store and smaller than git's 328 MB for the
same history; the index is 16% of pack plus index (8-9% with ADR 0038). Queries on a freshly
started server over the packed store, against the loose runs on the same
database just before the repack (current main, or the previous image for rows
it does not affect; first request / repeat):

| Query | Loose | Packed |
|---|---|---|
| `log` 100 | 122 / 53 ms | 52 / 38 ms |
| `log` 10,000 | 1.27 / 0.63 s | 0.79 / 0.71 s |
| Full file listing | 0.18 / 0.02 s | 0.46 / 0.01 s |
| `log path=Makefile` 50 | 0.17–0.22 / 0.09 s | 0.42 / 0.10 s |
| `blame Makefile` (stored) | 0.48 / 0.31 s | 0.37 / 0.39 s |
| `diff` 1,000 back | 18–65 / 11 ms | 115 / 15 ms |
| `search strbuf_addf` | 0.29 / 0.24 s | 0.45 / 0.24 s |

Repeat requests are unchanged; first requests that read many tree nodes or
file contents (listings, diffs, path logs, search) pay for decoding delta
chains until the decoded-object cache holds them.

### Linux, first 669,466 commits

The Linux kernel import was stopped at commit 669,466 (45% of 1,484,762) by
an importer bug (fixed in #66) and with 73 GB of loose blobs on a disk with
55 GB free. `leep-server repack --json` on that store, release image, same
VPS, default level 9 and fence:

| | |
|---|---|
| Loose objects before | 4,653,029; 66.0 GB logical, 73 GB on disk |
| Pack | 1.24 GB (1,244,502,985 bytes) |
| Index | 447 MB (446,690,872 bytes) |
| Blob directory after | 2.1 GB on disk, no loose objects left |
| Stored as deltas / whole | 4,417,908 / 235,121 |
| Time | 2 h 55 min: 49 min walking history, 1 h 45 min writing, 10 min fence, 10 min cleanup |

That is 35x smaller on disk, with no corrupt objects. Memory peaked at about
5 GB of the machine's 11 GB. The index is 26% of pack plus index, so the 96-byte record (a
32-byte base hash per object) is the next thing to shrink for histories of
this size. ADR 0038's index layout stores about 47-49 bytes per object
instead (projected 219-228 MB for this pack, 15% of pack plus index; see
"Packed blobs"). The import then resumed from the packed store.

### All of Linux

The whole Linux kernel history: 1,484,762 commits on `master` (head
generation 208,600), imported into Postgres 16 with filesystem blobs on a
4-vCPU, 12 GB VPS (149 GB data disk) that also runs other services.

**Import and storage.** The import stopped once at 1,442,634 commits when
the disk guard hit 86%; a full repack (ADR 0038 index, `leep:3e1966e`) then
took the store from 104 GB of loose objects to one 2.74 GB pack plus a
484 MB index (48 bytes per object for 10.08M objects) in 4 h 55 min
(1 h 23 min walking history), and the last 42,128 commits imported on top.

| Store, all of Linux | Size |
|---|---|
| git repository (bare clone) | 3.8 GB |
| Leep blobs: pack + index | 3.2 GB (plus loose objects of the last 42k commits until the next repack) |
| Leep Postgres, before path history | 8.3 GB (`changesets` 2.9 GB, skiplists 0.9 GB) |
| Leep Postgres, before path history, changesets compressed (ADR 0053, projected) | about 7.1 GB (`changesets` about 1.6-1.75 GB; see "Changeset compression") |
| Leep Postgres, with the full path-history index, v3 (retired) | 27 GB (`history-node-v3`: 25.4M rows, 24 GB of values) |
| Leep Postgres, all indexes (v4, log filter, search), changesets compressed | 11 GB (`changesets` 1.86 GB; "After #93 to #98") |

The v3 path-history index cost about 16 KB per changeset on Linux against
1.9 KB on git/git: Linux's directories hold thousands of names and its merges
bring in hundreds of paths from the second parent. It was the largest thing
Leep stored, until path-history v4 (ADR 0045, "Index size: packs (ADR 0045)")
replaced it. Measured on all of Linux, v4 is 2.68 GB of node parts plus
1.63 GB of trees, 4.3 GB against v3's 24 GB of values (5.6x smaller; "After
#84 to #91"), and 2.6 to 2.8 KB per changeset on Linux-shaped history
(extrapolated from the slice and the synthetic history). On the synthetic
one-million-changeset history the whole index is 1.19 GB ("One million
changesets of history"). Later, in a 13.2 GB database, the largest kinds
were `history-node-v4` 2.81 GB, `history-tree-v4` 1.93 GB and `skiplist`
1.20 GB (logical sizes; "Unreachable changesets (E4)").

**Repack after #80.** A second full repack over the finished store (10,358,516
objects, 329,002 of them loose), `leep:a3a75de`, 4 threads:

| Full repack of all of Linux | #69 (first repack) | #80 |
|---|---|---|
| Objects | 10.08M | 10.36M |
| Walk | 1 h 23 min | 23 min |
| Write | about 3 h 20 min | 44 min |
| Total, with the 10 min fence | 4 h 55 min | 1 h 18 min |
| Peak memory (anonymous, page cache excluded) | 6.2 GiB | 2.16 GiB |
| Pack + index | 2.74 GB + 484 MB | 2.82 GB + 508 MB |

9.73M of the 10.36M frames were copied from the old pack without
recompressing. The blob directory went from 11 GB (the old pack plus the
loose objects of the last 42k commits) to 3.7 GB.

**Building the path-history index.** The background warmer derived it for
`master` while the server ran (5 GB memory cap):

| Stage | Commits | Rate |
|---|---|---|
| Before #72 (first attempt) | 19,504 in 50 min | ~390/min, 7.25 GiB and growing; stopped |
| #72, stale planner statistics | | ~500/min, Postgres at 100% CPU |
| #72 after `ANALYZE` (#73, #75 make it permanent) | to 611,689 | ~2,500/min average |
| #78 | to 1,484,762 | 4,400–5,500/min on most of history, 2,000–2,600/min on the last, merge-heavy third |
| One merge (`7214dd4e`, work.thaw) | | about 30 min alone; #81 addresses the cause |

Memory stayed between 0.9 and 2.5 GiB throughout. From the first attempt's
projected 63 hours, the index took about 9.5 hours of wall time across the
code changes (including two restarts).

**Queries**, `leep:e643adf` (#78) over the finished index, packed store,
cold (first request after a restart) and warm:

| Query | Cold | Warm |
|---|---|---|
| `log` limit 100 | 0.28 s | 0.055 s |
| `log` limit 10,000 | 5.5 s | 1.27 s |
| full file listing (~90k files, 15 MB) | 14.4 s | 0.17 s |
| root tree / `Makefile` contents | 20 / 2.6 ms | 1.5 / 1.6 ms |
| `last-change Makefile` | 6.9 ms | 2.0 ms |
| `log path=Makefile` limit 50 | 0.40 s | 0.20 s |
| `last-change COPYING` (rare) | 55 ms | 38 ms |
| `log path=COPYING` limit 50 | 1.24 s | 0.84 s |
| `log` of a path that never existed | 184 ms | 1.8 ms |
| `blame Makefile` (derived once, then stored) | 47 s | 0.13 s |
| `blame COPYING` | 166 ms | 17 ms |
| diff head vs 1,000 back | 3.8 s | 0.17 s |
| diff head vs 20,000 back | 19.7 s | 0.36 s |
| merge-base head vs 1,000 back / 20,000 back / root | 54 / 4.9 / 8.5 ms | 2.9 / 2.7 / 4.0 ms |
| search a common token (limit 100) / a rare token | 1.6 s / 0.61 s | 1.5 s / 0.64 s |
| provenance, limit 10,000 | 0.98 s | 0.97 s |
| `log author=Junio` limit 100 | 154 s | 151 s |

Indexed history queries answered in milliseconds on 1.48M commits; the slow
rows were a cold full listing or deep diff (thousands of tree nodes decoded
one at a time), the first `blame` of a long-lived file, and `log author=`,
which had no index. The run below, after #84 to #91, measures the fixes.

#### After #84 to #91

`leep:dcf16c0` (main after #91) on the same store and VPS, which this run
had with two CPUs available to containers (`nproc` 2) and other services
beside it. Same query script, cold (first request after a restart) and warm.

**Path-history index v4** (ADR 0045, #84), rederived beside v3 with
`repair rederive --kind history-tree-v4` (`leep:b03750c`, before parallel
derivation):

| | v3 | v4 |
|---|---|---|
| Rows | 25.4M nodes + 1.48M trees | 233,792 parts + 1,484,762 trees |
| Values | 24 GB | 2.68 GB + 1.63 GB = 4.3 GB (5.6x smaller) |
| Build | | 10 h 6 min, peak 2.2 GiB, 0 rows that could not be recomputed |

The v3 rows are still in the database (33 GB in all); dropping them with
`repair drop --kind history-tree-v3` and `VACUUM FULL derived` is the last
step of the upgrade (OPERATIONS.md, "Upgrading") and was left out of this
run.

**Log filter index** (ADR 0047, #86): the first attempt (main at #90)
derived 636k changesets in 20 minutes, then stalled for over an hour with
memory growing to 3 GiB. `perf` showed the time in `merge_base` called per
chain of large back-merges (mainline merged into a topic branch, such as
"Merge tag 'v4.9-rc3' into xtensa-for-next", which brings in 30,248 commits
with 2,061 merges). #91 (ADR 0051) walks each merge once. Resumed with
`repair rederive --kind log-filter-v1 --missing --jobs 2`, the remaining
846,554 changesets took 12 min 37 s (1,118 a second), peak 595 MiB. The
index is 635 MB for 1,484,762 rows (430 bytes a changeset) plus 43,523
name rows (1.6 MB).

**Queries**, before (`leep:e643adf`, above) and after:

| Query | Before, cold / warm | After, cold / warm |
|---|---|---|
| `log` limit 100 | 0.28 s / 0.055 s | 0.23 s / 0.047 s |
| `log` limit 10,000 | 5.5 s / 1.27 s | 4.6 s / 1.19 s |
| full file listing (~90k files, 15 MB) | 14.4 s / 0.17 s | **1.35 s** / 0.21 s |
| root tree / `Makefile` contents | 20 / 2.6 ms | 72 / 9 ms cold, 1.8 / 2.0 ms warm |
| `last-change Makefile` | 6.9 / 2.0 ms | 6.3 / 2.0 ms |
| `log path=Makefile` limit 50 | 0.40 s / 0.20 s | 0.41 s / 0.17 s |
| `log path=COPYING` limit 50 | 1.24 s / 0.84 s | 1.15 s / 0.70 s |
| `blame Makefile` | 47 s (first, derives rows) / 0.13 s | 0.36 s (rows stored earlier) / 0.085 s |
| diff head vs 1,000 back | 3.8 s / 0.17 s | **0.70 s** / 0.20 s |
| diff head vs 20,000 back | 19.7 s / 0.36 s | **1.18 s** / 0.40 s |
| merge-base head vs 1,000 back / root | 54 / 8.5 ms | 167 / 3.9 ms cold, 5.0 / 3.7 ms warm |
| search a common token / a rare token | 1.6 s / 0.61 s | 3.3 s / 0.69 s cold, 1.4 s / 0.54 s warm |
| provenance, limit 10,000 | 0.98 s | 1.04 s / 0.96 s |
| `log author=Junio` limit 100 | 154 s / 151 s | **2.6 s / 0.52 s** |

The cold listing is 11x faster and the deep diff 17x, from batched tree
reads (#88); a rare author's log is 59x faster cold and 290x warm, from the
log filter index (#86, #91). The `blame Makefile` row is not a first blame:
its rows were stored by the earlier runs, so it measures reading them.
Search and merge-base cold times move with what the page cache held after
the restart.

**Concurrent lands** on this VPS (fresh database, `leep-land-bench`,
15 s per agent count):

| Changesets | Agents | Lands/s | Land p50 / p99 | Create p50 / p99 | 409s, CAS losses |
|---|---|---|---|---|---|
| 1 file | 1 | 76.2 | 2.1 / 3.4 ms | 6.9 / 9.1 ms | 0 |
| 1 file | 8 | 112.1 | 38 / 64 ms | 19 / 32 ms | 0 |
| 1 file | 64 | 152.7 | 233 / 405 ms | 120 / 192 ms | 0 |
| 10 files | 1 | 21.2 | 2.3 / 3.9 ms | 7.5 / 10.2 ms | 0 |
| 10 files | 8 | 40.7 | 59 / 97 ms | 28 / 48 ms | 0 |
| 10 files | 64 | 51.9 | 268 / 629 ms | 227 / 271 ms | 0 |

At 64 agents with one-file changesets that is 153 lands a second against
117 after #77 on this machine, with batches of 31 lands on average.

#### After #93 to #98

`leep:2d62448` (main after #95) on the same store and VPS, after the
retired v3 rows were dropped (`repair drop --kind history-tree-v3`, 1 h 36 min
before #93's storage-order walk, then `VACUUM FULL derived`: 33 GB to 12 GB).
Before is `leep:dcf16c0` on that same 12 GB store, so the rows below compare
code, not index sizes.

**Upgrade plan.** `leep-server upgrade-index` (#96) reported nothing to do:
every index this version reads is complete for the 1,484,762 changesets
reachable from `master`, and no retired rows remain. It took 7 min 11 s, most
of it `SELECT count(*) FROM derived WHERE kind = $1` (about 32 s per large
kind on this disk); the counts are what a plan prints, and an estimate from
`pg_class` would do for the plan.

**Changeset compression** (ADR 0053, #94), servers stopped:

| | Plain | Compressed |
|---|---|---|
| `compact-changesets --dry-run` | | 3.10 GB to 1.65 GB of values (1.87x) in 3 min 25 s |
| `compact-changesets` | | 1,484,762 rows rewritten in 5 min 25 s, one 64 KiB dictionary |
| `changesets` table after `VACUUM FULL changesets` (2 min 7 s) | 2.87 GB | 1.86 GB |
| database | 12 GB | 11 GB |

The 1.87x is above the 1.6 to 1.75 GB projected from the last 117,680
commits: older commits are shorter and more alike.

**Queries**, one cold and one warm pass each (single samples; the VPS runs
other services):

| Query | Before, cold / warm | After, cold / warm |
|---|---|---|
| `log` limit 100 | 0.31 s / 0.038 s | 0.31 s / 0.034 s |
| `log` limit 10,000 | 6.2 s / 1.15 s | **4.3 s / 0.90 s** |
| full file listing | 1.11 s / 0.19 s | 0.74 s / 0.18 s |
| `log path=COPYING` limit 50 | 1.09 s / 0.69 s | 0.88 s / 0.59 s |
| `blame Makefile` (rows stored earlier) | 0.48 s / 0.083 s | 0.19 s / 0.073 s |
| diff head vs 1,000 back | 0.58 s / 0.21 s | 0.59 s / 0.21 s |
| diff head vs 20,000 back | 0.71 s / 0.39 s | 1.15 s / 0.38 s |
| search a common token (`strbuf_addf`, limit 100) | 1.95 s / 1.49 s | 1.94 s / **0.42 s** |
| search a rare token | 0.57 s / 0.59 s | **0.19 s / 0.14 s** |
| provenance, limit 10,000 | 1.04 s / 1.02 s | 0.80 s / 0.81 s |
| `log author=Junio` limit 100 | 1.83 s / 0.55 s | 2.38 s / 0.55 s |

Search is 3.5x faster warm for a common token and 3 to 4x for a rare one
(#95). The cold common-token search is unchanged: it is spent reading the
filters and files from a cold page cache. The 10,000-entry log is 1.4x
faster cold and 1.3x warm, as on the sandbox; its cold time is the decoding of
12,481 changesets, now from zstd frames. The `blame Makefile` row reads stored rows,
so it does not measure #97's first blame (git/git, "First blame in
stretches"). The cold deep diff and the cold author log were slower in this
pass; a second pass right after `verify` put them at 0.63 s and 1.95 s cold
(0.35 s and 0.53 s warm), against 0.71 s and 1.83 s before, so neither
moved beyond the noise of single cold samples on this machine. That pass
also had a common-token search at 1.29 s cold / 0.40 s warm, a rare token at
0.18 s / 0.14 s, and provenance at 0.72 s.

**Concurrent lands** (fresh database, `leep-land-bench`, 15 s per agent
count), before and after:

| Changesets | Agents | Lands/s before | Lands/s after | Land p50 / p99 after | 409s, CAS losses |
|---|---|---|---|---|---|
| 1 file | 1 | 74.1 | 68.9 | 2.3 / 6.0 ms | 0 |
| 1 file | 8 | 109.8 | 100.7 | 41 / 71 ms | 0 |
| 1 file | 64 | 147.8 | 141.6 | 248 / 429 ms | 0 |
| 10 files | 1 | 21.7 | 20.9 | 2.3 / 4.4 ms | 0 |
| 10 files | 8 | 39.1 | 38.3 | 64 / 103 ms | 0 |
| 10 files | 64 | 47.9 | 47.6 | 260 / 589 ms | 0 |

Ten-file lands are unchanged. One-file lands are 4 to 8% slower, in line with
compressing each new changeset row before it is written; single runs on
this machine vary by about that much.

**Verify** (sample mode, 1 h 42 min against 1 h 46 min before compression)
was clean: 1,484,762 changesets (each one read back from its zstd frame and
its id re-hashed), 7,164,424 tree nodes and 3,194,092 blobs, and about 256
recomputed rows per derived kind with none missing or mismatched. The 29
missing `blame` rows are blames never asked for, which are derived on
demand.

### Incremental repack

ADR 0039, measured with `cargo run --release -p leep-server --example
incremental_repack -- <dir>`, which grows a synthetic history in a fresh
store (SQLite metadata, filesystem blobs, 20 directories, three files edited
per commit, one commit in twenty adds a file). It lands 10,000 commits with
an incremental repack every 500, then 20 rounds of 100 commits each followed
by an incremental repack, then one `--full` (sandbox VM, release build, no
fence):

| | Walk | Write | Total | Packs after |
|---|---|---|---|---|
| Incremental, 500 new commits (history up to 10,000) | 0.42–0.89 s | 0.88–1.56 s | 1.7–2.9 s | 1–3 |
| Incremental, 100 new commits (history 10,100–12,000), 15 rounds that only pack loose objects or merge small packs | 0.10–0.20 s | 0.17–0.32 s | 0.36–0.59 s | 2–5 |
| The same, the round that merged 5 packs (72,631 objects, 71,945 frames copied as they were) | 0.12 s | 1.35 s | 1.61 s | 1 |
| Full, 12,000 commits | 11.24 s | 4.08 s | 15.34 s | 1 |

The incremental walk stays at about 0.1 s per 100 new commits whatever the
history's depth, while the full walk grows with it. The pack count never
exceeded 5. Size: a store maintained only by incremental repacks had
10.44 MB of packs where `--full` gives 6.91 MB (indexes about 3.56 MB in
both), because the first new version of each path is written whole (its base
is in an older pack). Writing a whole copy of that base and a delta instead
was measured on every such chain head (about 256 per round): 3.6% larger
than writing the version whole.

### Automatic delta repack

ADR 0100. The storage corpora of the size study (Leep's own history at
89fb9ad: A, 231 commits, 803 files at the head; B, A plus 2,000 generated
one-file edits; Git after `git gc`: 4.84 MB and 6.58 MB), imported with
`leep-git import` into a fresh Postgres 16 database and filesystem store,
then a release `leep-server` with every flag at its default and **no
manual repack**, measured once the background repack had run and its fence
(6 minutes) had passed. Database sizes are net of an empty migrated
database (8.42 MB); shared 4-core host, single runs.

| | A: DB + blobs | B: DB + blobs |
|---|---|---|
| Before (89fb9ad), default steady state | 8.03 + 104.08 = 112.1 MB (23x Git) | 15.86 + 152.65 = 168.5 MB (26x) |
| Before, after a manual `repack --full` | 8.03 + 5.38 = 13.4 MB | 15.86 + 6.66 = 22.5 MB |
| **Now, defaults, settled** | **8.09 + 5.38 = 13.5 MB (2.8x Git)** | **15.84 + 6.66 = 22.5 MB (3.4x)** |
| Now, 60 s after start (inside the fence) | blobs 74.3 MB | blobs 124.2 MB |

- One run each, 9 s (A) and 12 s (B) after the server started: 6,665
  objects in 3.5 s (walk 0.23 s) and 16,241 objects in 7.0 s (walk 1.8 s),
  on the nice-19 thread. Each wrote the same pack bytes as `--full`
  (about 5.09 and 5.94 MB): the import packs' whole frames were
  compressed, not copied.
- Inside the fence the replaced import packs and the packed loose copies
  stay on disk (the 60 s row); they are deleted when it passes.
  `leep_blob_store_size_ratio` settles at 0.037 (A) and 0.032 (B).

Per land (corpus C: A plus 200 one-file and 200 three-file lands, one a
second through the CLI, as in the size study), blob store growth once
settled:

| | Bytes per land |
|---|---|
| Before (89fb9ad), defaults: loose and raw until someone repacks | 48,054 (one file) to 57,965 (three files) |
| Before, after a manual incremental `repack` (average of all 400) | 1,994 |
| **Now, defaults, settled (average of all 400: pack plus index)** | **2,192** |

The 400 lands took four runs after the import's: 420 objects (the max
age), 1,830 (1,410 loose plus the first run's pack, folded in by the
geometric rule), 2,800 (972 loose plus the previous pack) and 2 stragglers
no ref reaches, in 0.38, 0.66, 0.63 and 0.02 s; each a single batch. For this run `--auto-repack-max-age` was 2 minutes
instead of 30, so the tail below the thresholds settled within the
measurement; the sizes do not depend on it. Between runs the lands' objects
are loose (up to 56 MB here, at the 400th land), as before.

Land latency: the write path is unchanged. The ratio bench
(`scripts/perf-ratio.sh`, base 89fb9ad, this 4-core host) passed 23 of 23
checks with the defaults and with `LEEP_AUTO_REPACK_CHECK_INTERVAL=0` (so a
run lands inside the bench); one more run of each failed one wall-time
p99 each (land-bench land p99 203.8 ms and 477.1 ms in a single B run, the
other B run 43 ms; swarm sync p99 99.3 ms once), the same size of outlier
as the A runs show (swarm land p99 146.5 ms against 21.2 ms). Counts
(statements and bytes per land, CAS losses, pool use) matched in every run.

### Consolidating delta repack

ADR 0107. The land-driven corpus: corpus B's base imported, then its 2,000
edits landed as 400 heads (every fifth edit, `leep-git import --rev`, one
every 0.3 s) beside a release `leep-server` with the warmer on and the
background intervals cut (`--auto-repack-check-interval 1s`,
`--auto-repack-max-age 2s`, `--background-repack-fence 3s`,
`--auto-compact-interval 2s`, and for this change
`--auto-repack-consolidate-age 2s`), then `gc` and `VACUUM FULL`, a second
server in `--derived-segments retire` for every family, `gc` and `VACUUM
FULL` again. Postgres 16, Git's `objects/` after `git gc` 6.354 MB, shared
4-core host. The breakdown of the blob store is by object kind and pack
record.

| | Before (bc38483) | ADR 0107 |
|---|---|---|
| File versions, whole frames | 2,485 frames, 12.76 MB | 811 frames, 2.45 MB |
| File versions, deltas | 3,483 frames, 1.80 MB | 5,157 frames, 1.90 MB |
| Tree nodes, whole frames | 1,082 frames, 0.67 MB | 344 frames, 0.16 MB |
| Tree nodes, deltas | 9,001 frames, 0.62 MB | 9,739 frames, 0.65 MB |
| Pack indexes | 0.71 MB | 0.71 MB |
| **History objects** | **16.56 MB** | **5.87 MB** |
| Derived segments, live (data and index) | 6.16 MB | 6.32 MB |
| GC mark segment | 0.59 MB | 0.59 MB |
| Segment blobs tombstoned, still in a pack | 0.95 MB | 0.38 MB |
| **Blob store** | **24.46 MB** | **13.15 MB** |
| Database | 2.46 MB | 2.46 MB |
| **All storage** | **26.92 MB (4.24x Git)** | **15.61 MB (2.46x Git)** |

- The "before" breakdown is of the same run on SQLite (blob store
  24.25 MB); the totals are Postgres. History objects end where
  `repack --full` puts them (6.07 MB at bc38483, the same frames), less
  0.20 MB because first versions are now compressed at level 9 instead of
  copied from level-1 land frames.
- 52 delta runs and 41 consolidations (judged after each run and when
  nothing waited) over the 400 heads, each 0.19 to 0.75 s (10.4 s in all)
  for 4.8 to 12.5 MB of packs, the walk reused from the judgement. Each
  saved 95 to 110% of what its sample predicted (12.28 MB saved of
  12.35 MB predicted). The retire phase's server found no frame to
  compress in the largest pack's history and ran one consolidation, which
  dropped the 1.12 MB of segment blobs the first `gc` had deleted, as
  predicted to the byte.
- The tombstoned segment blobs are those the last `gc` deleted, after the
  server stopped; a running server drops them at its next consolidation
  once they pass the floor.
- What remains above 2x is not in packs: the derived segments of the 400
  indexed heads (6.32 MB, of which the code search rows of `content-v1`
  are most; the whole import alone holds 3.03 MB) and the GC mark
  segment. Every head is inside the 14-day search retention window here.
  If the content segments shrank to the import's size once retention
  lapses, the total would be about 12.2 MB, 1.9x Git: an estimate, not
  measured (retention reads the ref log 300 s past its window, so a short
  run cannot show it).

Per land, on wide edits (each land edits a file the recent ones did not),
the storage size guard's wide phase settles at 414 to 422 blob bytes a land
on both backends, against 1,900 with `--auto-repack-consolidate off`
(below).

### Automatic changeset compaction, chain cap 63 (ADR 0101)

The corpora of "Automatic delta repack" above (A: Leep's own history,
Git 4.84 MB; B: A plus 2,000 one-file edits, Git 6.58 MB), imported into a
fresh Postgres 16 database and filesystem store, then a release
`leep-server` with every flag at its default, measured once no loose
object or retired pack was left, every changeset row was compressed and
nothing changed for 30 s. The base is 827d550 (ADR 0100), measured again
on the same host in the same session; database sizes are net of an empty
migrated database (8.42 MB); shared 4-core host, single runs.

| | A: DB + blobs | B: DB + blobs |
|---|---|---|
| Base (827d550), defaults, settled | 8.06 + 5.38 = 13.44 MB (2.8x Git) | 15.86 + 6.66 = 22.52 MB (3.4x) |
| **Now, defaults, settled** | **9.05 + 5.03 = 14.08 MB** | **16.66 + 6.08 = 22.74 MB** |
| Base, then `VACUUM FULL changesets` | 8.00 + 5.38 = 13.38 MB | 15.83 + 6.66 = 22.49 MB |
| **Now, then `VACUUM FULL changesets`** | **7.58 + 5.03 = 12.61 MB (2.6x Git)** | **14.16 + 6.08 = 20.24 MB (3.1x)** |
| Changeset rows (`id` and `data`, logical) | 2.09 to 0.77 MB | 3.49 to 1.13 MB (`data` alone 3.41 to 1.06) |
| Pack, chain cap 32 to 63 | 5.08 to 4.73 MB | 5.94 to 5.36 MB |

- The server trained one dictionary at its first step (30 s after start
  in the build measured, before the start was moved to 2 minutes; sizes do
  not depend on it): 16 KiB on A's 231 changesets, 60 KiB on B's 2,231 (the second
  tier), and rewrote every row in one pass (A: 0.3 s).
- **On Postgres the pass leaves the rows' old versions as free space** in
  `changesets` and its TOAST table until later rows reuse it, so right
  after the pass the table is larger (A: 1.66 to 2.48 MB, B: 3.35 to 4.08
  MB) and the database is too. The next changesets fill that space
  (below); `VACUUM FULL changesets` returns it at once (A: 1.01 MB, B:
  1.57 MB). Stores whose rows are written after the dictionary exists (any
  store past its first 100 changesets) never pay this.
- The longer chain cap saves 0.35 MB on A and 0.58 MB on B; B's hot files
  are edited 2,000 times.
- Measured before the step took a Postgres advisory lock, sampled at most
  16 MiB, required 12% for a replacement and rewrote SQLite rows in one
  statement per batch. None of that changes these sizes: each store got
  one dictionary from samples under 16 MiB, and one pass.

Per land (corpus C: A plus 200 one-file and 200 three-file lands through
the CLI, one a second, `--auto-repack-max-age 2m` as in ADR 0100's
measurement), growth from the settled import to settled after the 400th
land, averaged over all 400:

| Bytes per land | Base (827d550) | Now |
|---|---|---|
| Blob store (pack and index) | 2,198 (1,883 + 315) | **1,515** (1,200 + 314) |
| Database | 26,030 | 25,559 |
| ... changeset rows (`id` and `data`, logical) | 300 | 211 |
| ... `changesets` table | 451 | 61 (the space the pass freed) |
| ... `derived` table | 23,859 | 23,941 |

The database's growth per land is the indexes (search alone is 13.5 KB a
land here, three-file lands included), which this change does not touch;
the changeset row is 30% smaller. The blob store grows 31% less a land.

Land latency: the land path is unchanged; the compaction runs on a
nice-19 thread with its own connection and rests three times as long as
each batch took. The ratio bench (`scripts/perf-ratio.sh`, base 827d550,
this host): with an earlier version of this change, whose first step ran
30 s after start (inside the bench's swarm) with batches of 500 and a 10 ms
pause, four runs failed one to three wall-time p99 checks each (for
example swarm sync p99 2.6x against the same build with `--auto-compact
off`), and one with `LEEP_AUTO_COMPACT=off` passed. With the first step
after 2 minutes, batches of 250 and the rest of three times each batch, two
runs passed 23 of 23 checks (statements per land 0.99-1.02x, bytes per land
0.99-1.01x: the bench ends before the first step), and so did a run with
`LEEP_AUTO_COMPACT_INTERVAL=20s`, whose step trains and passes inside the
swarm: swarm write bytes per land 0.69x (rows written compressed), database
bytes per land 1.03x (the rewritten rows' old versions), every p99 within
noise.

### Delta chain cap

ADR 0101 raised the writer's cap from 32 to 63 deltas. `cargo run
--release -p leep-store --example chain_depth_latency` writes 260 versions
each of a 6 KiB and a 53 KiB source-like file (one line changed per
version, one added every eighth), packs them with a full repack whose hints
chain every version to the one before, and times the first `get` of the
deepest version (40 samples) and of every version: on a filesystem store
with the pack dropped from the page cache (`posix_fadvise DONTNEED`) and a
fresh store before each read, and on an object store simulated as S3
(`object_store::throttle`: 20 ms a request plus 10 ns a byte, a fresh store
before each read, 10 samples). 4-vCPU sandbox, release build, quiet host, two runs (ranges are the two
runs' means; p99 in brackets).

| Cap | Pack of 520 versions | 6 KiB file: deepest, fs cold | 53 KiB file: deepest, fs cold | 53 KiB file: any version, fs cold | 53 KiB deepest, S3 simulated |
|---|---|---|---|---|---|
| 32 (before) | 112,388 bytes | 0.25-0.28 ms (0.5-0.9) | 0.62 ms (1.6-2.4) | 0.36-0.39 ms | 43.2-43.5 ms |
| **63** | **79,015 bytes** | **0.37-0.38 ms (0.8-0.9)** | **1.0-2.4 ms (3.1-5.4)** | **0.63-0.92 ms** | **43.8 ms** |
| 128 | 56,489 bytes | 0.65-0.67 ms (1.0-1.1) | 1.8-4.7 ms (2.8-8.1) | 1.0-2.3 ms | 45.5-45.7 ms |

- **Size.** The pack of the 520 versions shrinks by 30% at 63 (50% at
  128): a whole version every 64 instead of every 33.
- **Filesystem, cold.** A read plans the whole chain from the index and
  asks the kernel for every frame at once, so the extra frames cost decoding
  (zstd with the base as a dictionary, then BLAKE3 of each link), not disk
  round trips: the deepest version of the small file is still under a
  millisecond and that of the 64 KiB file a few milliseconds. The
  decoded-object cache (64 MiB) serves neighbouring versions after the
  first read.
- **Object store.** One ranged request for the chain's frames either way;
  the extra frames are a few KB, so the time is the request's.
- **Budgets.** The operation budgets (ADR 0081) count store calls, and a
  read is still one call (`get`, or `get_many` for a batch) on the
  filesystem and one ranged request on an object store, so none moves.
  The cold-read figures of "Packed blobs" (first read mean 190 us, p99
  about 1 ms, mean chain 13 at cap 32) grow at most with the chain's
  length on the deepest versions; at cap 128 the 53 KiB file's deepest
  version took 1.8-4.7 ms. Neither cap breaks a budget; 128 was not
  chosen for compatibility, below.
- **Why 63, not 128.** Readers before ADR 0101 decode at most 64 frames for
  one object, so 63 deltas over a whole frame is the longest chain the
  previous release, and a downgrade, can read; 128 would have been a format
  change. Readers now accept 256 frames, so a later release can raise the
  cap with no format change.

### Storage size guard

`cargo test -p leep-e2e --test storage_size` (ADR 0101) holds the size of
a default server's store under budgets in CI. A deterministic history (24
source-like files, 50 commits of one to three files with real-looking
messages) is generated in the test, imported with `leep-git`, and 60
edits (one file, one in five three files) land through the HTTP API.
Every storage flag is at its default except how soon background work runs:
`--auto-repack-check-interval 1s`, `--auto-repack-max-age 2s`,
`--auto-repack-consolidate-age 2s`,
`--background-repack-interval 1s`, `--background-repack-fence 3s` (with
`--request-timeout 2s`) and `--auto-compact-interval 2s`. Sizes are read
once nothing changes for 2 s with no loose object, no retired pack and
every changeset row compressed. It takes about a minute.

| Checked | SQLite: measured / budget | Postgres: measured / budget |
|---|---|---|
| Blob store bytes per land, settled | 469-474 / 600 | 469-474 / 600 |
| Database bytes per land, settled | 9,284-10,035 / 12,600 | 12,014-13,243 / 16,600 |
| All storage (database above an empty one, plus blobs) over Git's `objects/` after `git gc` (149 KB) | 6.01-6.31x / 7.9x | 8.84-9.24x / 11.6x |
| `leep_blob_store_size_ratio` | 0.080 / 0.10 | 0.080 / 0.10 |
| Code search blob rows and keyframes per land (key and value bytes) | 1,368-1,616 / 1,990 | 1,267-1,579 / 1,990 |
| ... over what whole rows of the landed files take (2,001 a land) | 0.68-0.81 / 0.99 | 0.63-0.79 / 0.99 |
| One `gc` after the lands (servers stopped): mark segment bytes per mark (749 marks) | 32.0 / 40 | 32.0 / 40 |
| ... database bytes it adds per mark (a `gc-mark-v1` row was about 100 and 167) | 0 / 12 | 21.9 / 28 |
| Then a server in `--derived-segments retire` (waits cut): derived segment bytes per changeset (index and data blobs; about 120 changesets) | 57.0-59.2 / 75 | 57.0 / 75 |
| ... over the key and value bytes of the `skiplist` and `history-tree-v4` rows they replace (64.5 KB) | 0.106-0.111 / 0.14 | 0.106 / 0.14 |
| ... family `changeset-v2` (ADR 0105): segment bytes per changeset | 73.5 / 92 | 73.5 / 92 |
| ... over the key and value bytes of the `generation`, `last_merge-v1`, `root_tree` and `log-filter-v1` rows they replace (27.9 KB) | 0.316 / 0.40 | 0.316 / 0.40 |
| Blob store bytes per wide land (48 lands, each editing the next file, 0.4 s apart, at the end), settled | 414-422 / 530 | 414-422 / 530 |

Budgets were about 1.5 times the measured values (two runs each when set
by ADR 0101; the database lines were measured again and tightened, and the
search lines added, by ADR 0102, ten runs on each backend, keeping at least
40% over the worst database run and 25% over the worst search run). ADR
0103 added the `gc` lines and measured everything again (five runs on each
backend; the ranges above), and tightened the blob, database, ratio and
blob store ratio budgets to at least 25% over the worst run. ADR 0104 added
the derived segment lines (three runs on each backend; the other lines read
as before, one SQLite run at 10,444 database bytes a land and 6.48x, inside
their budgets, since a default server in mode `build` seals nothing in a
store this small and quiet for less than 10 minutes). ADR 0105 added
the `changeset-v2` lines (three runs on each backend, the same bytes every
run; the `changeset-v1` lines measured as before) and moved no other
budget. ADR 0104 left the
search budgets alone (one SQLite run reached 1,616, 23% under the budget). The
search blob budgets still fail if blob rows are written whole again (2,001
bytes a land, a share of 1.0); the share is high for a
history this short, where most files are edited about three times and
most of the bytes are the keyframes promoted from the import's whole rows
(on corpus C, a tenth: "Blob trigram patches and retention"). Because the
60 lands outrun the warmer, which then indexes only some heads and may find
no indexed predecessor, the guard counts patches directly too: 10 more
one-file lands after the measurement, each waiting until the warmer
indexed its head, must store at least 9 patches (10 of 10 in every run on
both backends). The ratio
to Git is high because the history is tiny: the search and history indexes
and Postgres's per-table pages dominate; the corpora above are the precise
measure. A change that stops the automatic repack or compaction fails too,
as the store never settles (90 s). When a change moves a line on purpose,
measure again and move the budget in the same change, with the reason.

Since ADR 0107 the guard ends with 48 wide edits on a server started
again after every other check (each edits the next of the 24 files, 0.4 s
apart, so each delta run stores the first version it sees at each path
whole) and checks the blob bytes per wide land once the delta packs are
consolidated (`--auto-repack-consolidate-age 2s`, and ratio 64 for this
phase: its packs now hold the gc mark and derived segments, and in a store
this small an eighth of them is more than 48 lands gain): 414 to 422 in
nine runs over both backends, budget 530, against 1,900 with consolidation
off, so the budget fails without it. The other lines read as before
(blobs 469 to 474 a land). The `content-v1` share depends on how many
search row bytes the lands leave, which follows how far the warmer keeps
up: on a host shared with other heavy work, 8 of about 30 runs of this
change read 0.27 to 0.41 against its budget of 0.24 (search rows of 687 to
695 bytes a land instead of about 1,500; two of them with consolidation
off), and bc38483 read 0.19 and 0.23 in the same hours.

Since ADR 0106 the guard's retire step names every family, so the code
search rows (all live in this short history) are sealed and retired too:
394 to 470 bytes of `content-v1` segment a key, 0.148 to 0.185 of the 380
to 483 KB of rows they replace (six runs, both backends; budgets 590 and
0.24).

`leep-soak --max-blob-store-ratio` (default 0.9) fails a soak whose
`leep_blob_store_size_ratio` exceeds it in the second half, on samples
taken after the server's first automatic delta repack; the soak's server
runs with `--auto-repack-max-age 2m` so a short soak repacks. In a
4-minute soak (50 agents, Postgres) the repack ran every minute and the
ratio read 1.0 before the first run, then 0.78, 0.70 and 0.67: the soak's
files are tens of bytes and its tree nodes mostly hashes, which neither
deltas nor zstd shrink much. The bound catches a repack that stopped
running or compressing (about 1), not a few percent.

### Repack memory and time

A full repack of all of Linux (10.08M objects) on the VPS peaked at about
6.2 GiB, roughly 620 bytes per object, and took 4 h 55 min (1 h 23 min
walking, the rest writing). Almost all of that memory was per-object
structures keyed by 32-byte hashes, each hash held several times over:

| Held during a full repack (bytes per object) | Before | After |
|---|---|---|
| Walk output (object, base) | 65 (`(Hash, Option<Hash>)`) | 8 (two `u32` ids) plus each hash once, 32 |
| Walk's seen set, roots, changeset maps | 40-80, plus 64 and about 350 per changeset | 1 bit, plus about 10 for the id table and 60 per changeset |
| Sources (loose path and mtime, packed entry) | 170-340 in a `HashMap<Hash, Source>`, plus about 100 of path per loose object | 16 in two arrays by id |
| Live set, placed set, write order, old bases | 40-80 + 40-80 + 65 + 65 | one sorted hash table of 32 (ids are ranks), 8 for the order, 1 bit placed |
| Written map and index records | 50-100 + 72 | 4 (position) + 1 (depth) + 28 (four arrays) |
| Index encoding | 8 + 45 (the whole new index in memory) | 4; the index is streamed to its file twice, once for its id |
| Old pack index, loaded by the store | 45 | 45 (unchanged) |
| Base cache | 256 MiB of data, plus about 150 bytes of bookkeeping per entry without a count limit (280 MB for small objects) | 256 MiB including bookkeeping, at most 131,072 entries |

Measured with `cargo run --release -p leep-store --example repack_scale`
(synthetic 350-byte objects in chains of 32, written in batches of 500,000
and packed incrementally, then `full` in a fresh process; peak is `VmHWM`;
4 vCPU sandbox, release build, the same input copied for each run):

| Full repack of a packed store | Before: peak / write | After: peak / write |
|---|---|---|
| 1,000,000 objects | 1,307 MB / 21.4 s | **315 MB** / 14.0 s |
| 3,000,000 objects | 2,230 MB / 58.4 s | **601 MB** / 48.0 s |
| Slope | 462 bytes per object | **143 bytes per object** (45 of them the old pack's index) |

Projected to Linux's 10.08M objects: about 1.6 GB instead of 6.2 GiB. Every
pack and index above was byte-identical between the two binaries.

Time. Writing was single-threaded, and each object is compressed twice
(whole, and against its base, to keep the smaller), so zstd at level 9 took
nearly all of it. Compression now runs on one thread per CPU
(`--threads`): a reader thread reads objects in order, worker threads make
both candidate frames, and a writer thread picks between them in order with
the same rules (the base written, within the chain cap, the delta smaller),
so the bytes do not depend on the thread count. Whole frames reuse one zstd
context per thread (about 15% of single-threaded write time went to creating
contexts and clearing their tables); a delta's context borrows its base, so
it is still made per frame. The walk reads changesets and root trees in
batches of 1,000 and reads tree nodes through the shared tree cache (the
parent's node is usually the one just read). The fsyncs are one per pack and
index and do not show in profiles.

Full repacks on SQLite stores imported with `leep-git import`, the same
input copied for each run (4 vCPU sandbox with another build running beside
it; walk / write / total, peak RSS):

| | Before | After |
|---|---|---|
| git/git to v1.7.0: 21,205 changesets, 71,122 loose objects (1.21 GB) | 33.0 / 85.6 / 120.7 s, 405 MB | **12.7 / 24.4 / 39.1 s**, 433 MB |
| Linux to v2.6.16: 21,109 changesets, 168,402 loose objects | 52.7 / 163.4 / 220.3 s, 484 MB | **27.4 / 39.4 / 71.4 s**, 501 MB |
| git/git v1.7.0 packed plus v1.8.0 loose (38,796), incremental, merging the pack | 21.6 / 48.1 / 70.7 s, 486 MB | **13.2 / 18.2 / 32.7 s**, 530 MB |
| The same store, `--full` | 47.3 / 47.4 / 95.7 s, 537 MB | **23.6 / 19.2 / 43.7 s**, 565 MB |

The pack and index files were byte-identical (same checksums) in every
row. At these sizes the fixed caches (256 MiB of bases, 64 MiB of decoded
objects, 32 MiB of tree nodes) dominate peak memory, and the new writer
holds up to 64 MiB of objects in flight and a zstd context per thread, so
peak RSS is 5 to 10% higher; the per-object savings show from about a
million objects. With every frame copied from an old pack (the synthetic
runs above), compression is idle and the single reader, which decodes each
object and checks its hash, sets the pace. Decoding on the worker threads
is the next step for merge-heavy repacks.

## Cold queries

The cold full listing (14.4 s), deep diff (19.7 s) and first `blame
Makefile` (47 s) on all of Linux, reproduced on a synthetic history with
`cargo run --release -p leep-server --example cold_queries`, which builds a
Linux-shaped history (`build`), and times one query on freshly opened
stores (`query`, a 256 MiB blob cache in front as in `leep-server`).

**The store.** `build --commits 60000` (stopped by a time limit at 57,345
changesets; `finish` then pointed `main` at the changeset of the highest
generation, 7,802, and derived its path history), then `leep-server repack
--full`: 706,331 objects, 599,701 of them deltas, a 73 MB pack and a 32 MB
index. At the head: 3,211 directories, 86,684 files, and a 1,825-line root
`Makefile` that 1,764 first-parent changesets changed, directly or by merge.
Commits per generation are 7.3, against 7.1 for Linux. Postgres 16 in a
private cluster, filesystem blobs, a 4-vCPU sandbox shared with other jobs.
Cold means: page cache dropped (`echo 3 > /proc/sys/vm/drop_caches`),
Postgres restarted, a new process.

**Where the time went**, `derive/history-index-size` (b03750c):

- *Listing and diff.* `list_files` read one tree node at a time, depth
  first; `diff` the same for both sides. Each node is the head of a delta
  chain of up to 32 frames (each tree node is a delta on its directory's
  previous version, so a head node decodes 16 on average), and the chain's
  frames, written with the changesets that made them, lie far apart in the
  pack: every frame was one synchronous `pread` from a cold disk. The
  listing spent 9.85 of 10.0 s in 3,211 sequential blob reads on a busy
  disk, about 2 s on a quiet one.
- *Blame.* About 18,600 sequential round trips for 1,896 examined
  changesets: per step a history-index lookup, the changers' generations,
  a skiplist descent from the top (3,800 skiplist reads), the changeset (for
  its parent), the parent's root tree and root node (to compare the file), a
  cached-blame lookup per changer (1,765), one file version read at a time,
  and a changeset read per distinct changeset at the end. Replaying the
  versions copied every line's text through every version (1,825 lines times
  1,764 versions), about 1.5 s of CPU.
- *Opening the pack.* The first read after a start checks the whole index:
  350 ms for 706,331 objects, a single-threaded pass of random reads of the
  index that grows with it (10.36M objects on Linux).

**Changes:**

- `BlobStore::get_many` (default: 32 `get`s at a time). The filesystem
  store splits it over up to 16 blocking tasks, each of which first plans all
  its chains from the index and asks the kernel for every frame
  (`posix_fadvise WILLNEED`) before decoding; `CachedBlobStore` serves hits
  and forwards misses in one call. A single `get` of a chain prefetches its
  frames too.
- `list_files` and `diff` walk breadth first and read each level (up to
  1,024 nodes) with one `get_many` (`Repo::read_trees`).
- Blame: the walk keeps every skiplist entry it has read by generation and
  starts each descent from the nearest known point, takes the parent from
  the skiplist instead of reading the changeset, and remembers skiplist
  generations; the files at the parents are read 64 steps at a time (one
  batched root-tree read, one `get_many` per directory level), cached blames
  32 changers at a time, versions 64 at a time with one `get_many` and
  diffed on four threads; lines carry (changeset, line) until the last
  version supplies their text; summaries are one `get_changesets`.
- The pack index check reads only the fields each check needs and runs on up
  to 8 threads for indexes of 65,536 objects or more (350 to 110-140 ms here).
- A decoded chain hashes each link once: links share the kind (tree node or
  file) of the link below, which is tried first.

**Results**, the same store, cold, median of three interleaved rounds (load
average 4-6 from other jobs):

| Query | Before | After |
|---|---|---|
| Full file listing (86,684 files) | 2.22 s | 0.51 s |
| `blame Makefile` (1,764 changers, nothing cached) | 10.48 s | 5.02 s |
| Diff head vs 1,000 first parents back (9,635 entries) | 2.74 s | 0.62 s |
| Diff head vs 3,000 back (18,786 entries) | 3.13 s | 0.73 s |

On a busy disk (load average 12, the first round measured) the listing went
from 10.0 to 1.3 s and the 1,000-back diff from 3.4 to 1.8 s. Blame's store
calls, cold:

| Calls | Before | After |
|---|---|---|
| history-index rows | 2,852 | 2,852 |
| skiplists | 3,800 | 1,926 |
| generations | 2,489 | 753 |
| changesets | 2,203 | 1 batch (307) |
| root trees | 1,896 | 30 batches (1,895) |
| cached-blame lookups | 1,765 | 56 batches (1,764) |
| blob reads | 3,660 | 58 `get_many` (3,659) + 1 |

Blame is now mostly the history-index lookup and skiplist read of each step,
which depend on the step before. On Linux the same causes apply at about 26
times the history (and a 508 MB index), so the 14.4 s, 19.7 s and 47 s rows
should fall by similar factors; they have not been remeasured there.

## Search and long logs

On all of Linux (above, "After #84 to #91") a search for a common token took
3.3 s cold and 1.4 s warm, and `log` limit 10,000 4.6 s cold and 1.19 s
warm. Reproduced on two local stores, Postgres 16 in a private cluster
(`fsync` off), filesystem blobs repacked with `repack --full`, release build,
a 4-vCPU sandbox shared with other builds (load average 7 to 13 throughout;
the server and Postgres ran at `nice -15`):

- *git/git*: all 82,513 commits imported with `leep-git import` (in four
  stages, repacking between them for disk), the search index derived with
  `derive-search main`; 4,737 files at the head.
- *Linux-shaped tree*: `cargo run --release -p leep-server --example
  cold_queries -- build <meta> <blobs> --commits 0` (82,765 files in 3,211
  directories, a few of them with thousands of files), repacked and indexed
  the same way.

Cold is: Postgres restarted, page cache dropped, a new server process, first
request. Warm is the median of 8 requests after it. Each row is the median of
3 (git/git) or 2 (Linux-shaped) such rounds, base and new interleaved.

**Where the time went.**

- *Search.* The walk opened one directory at a time: one `get_derived` for its
  filter, one `read_tree`, then one `get_derived` per file, 16 in flight. A
  search for a token near the end of the tree in path order (Linux's
  `strbuf_addf` lives in `tools/`) paid a round trip for every directory
  before it and one for every 16 files in directories its filters did not
  rule out: on the Linux-shaped tree, 1,879 files and 115 directories for one
  match. Matching ran on the task that polled the pipeline, one file at a
  time.
- *Log.* `log` limit 10,000 on git/git spent 350 ms walking and 65 ms
  encoding 19.5 MB of JSON (instrumented build, warm). The walk was 47
  read-ahead batches of 256 changesets, read one after another, at about
  7 ms each; most of that was decoding the answers on one thread (postcard,
  the id check, and a clone of every changeset in the store's batched read),
  not Postgres. Encoding allocated a `String` for every hash written.

**Changes.**

- Search opens a directory with one `get_derived_many` for its
  subdirectories' filters and one for its files' rows, then one `read_trees`
  for the subdirectories that survive, and opens the subdirectories of the
  directory it is in ahead of the walk, four at a time per search, on their
  own tasks (aborted if the search stops early). Matching runs on blocking
  threads. Results, their order and `truncated` are unchanged; under
  truncation `dirs_pruned` now also counts pruned siblings of the directories
  the walk entered.
- The log's read-ahead issues two batches at once on separate tasks when the
  walk expects to visit more than one batch, while the changesets it has read
  and not yet visited number fewer than the limit (so it reads about as far
  past the limit as before: 12,481 changesets for 10,000 entries on git/git,
  against about 12,000).
- Batched changeset reads hand each decoded changeset to its request instead
  of cloning it (only repeated ids clone).
- A log of more than 512 entries is encoded in chunks of 512 on blocking
  threads and streamed in order, after the walk has finished (so a failed walk
  still gets its error status). The body is byte-for-byte what one-piece
  encoding gives. Hashes are hex-encoded on the stack in every JSON response.

**Results** (ms, base `fc98b7f` / after; answers compared byte for byte):

| Query | Cold | Warm |
|---|---|---|
| git/git: search `strbuf_addf`, limit 100 | 160 / 158 | 97 / 54 |
| git/git: search `xdl_cleanup_merge` (1 file) | 150 / 88 | 79 / 35 |
| git/git: `log` limit 10,000 (19.5 MB) | 845 / 627 | 450 / 325 |
| git/git: `log` limit 100 | 67 / 60 | 16 / 14 |
| Linux-shaped: search `file 8165` (4 files near the end) | 324 / 140 | 229 / 36 |
| Linux-shaped: search `of file 81657 lorem` (1 file) | 334 / 164 | 184 / 40 |
| Linux-shaped: search `rem dolor` (trigrams in every file, no match; scans 256 MiB) | 11,665 / 5,145 | 11,239 / 5,085 |

The git/git searches are small (926 files considered); their cold time is
mostly reading the matched files' delta chains from a cold pack. The
Linux-shaped tree shows what the round trips cost on a large tree: 5 to 6
times faster warm and twice as fast cold. On all of Linux, where the large
directories' filters are saturated and the walk reaches thousands of
directories before `tools/`, the search should improve at least as much; it
has not been remeasured there. The long log is 1.4 times faster: two lanes
overlap the round trips, but decoding is the larger part and two threads is
all the VPS has. Its first byte arrives sooner than the whole body did
(470 to 319 ms warm in another interleaved run). The next step for the log is the store's decoding: every changeset
is decoded, re-encoded and hashed to check its id.

### Summary log entries and batched path logs

All of git/git (82,542 commits, `main` at generation 26,499) imported with
`leep-git import` in six stages with a repack after each (1,050 s of import
in all, then one 188 MB pack), into Postgres 16 in a private cluster
(`fsync` off, over TCP on loopback); the warmer derived the path-history and
log-filter indexes in 144 s. Release builds on a 4-vCPU sandbox shared with
other builds (load average 6 to 7). Each query on a freshly started server
(`--warm-interval 0`): the first request, then the median of 7 repeats, in
two rounds with base and new servers interleaved (both rounds shown).

**What a log entry holds.** A full entry averages 1.95 KB of JSON here, not
mostly changed paths: of `log` 10,000's 19.5 MB, `changes` are 6.8 MB (35%),
messages 7.1 MB (37%) and `extra` 1.8 MB (9%, the importer's `git.*` keys).
Dropping only `changes` (an experimental entry keeping the whole message and
`extra`) gave 12.6 MB, 1.5 times less. `fields=summary` keeps the message's
first line and the `agent.*` keys, as blame's per-changeset summary does:
4.4 MB, 4.4 times less.

| `GET /v1/log/{main}` | Bytes | First | Repeat |
|---|---|---|---|
| `limit=100`, before | 197,683 | 60 / 66 ms | 23 / 16 ms |
| `limit=100`, after (full, unchanged bytes) | 197,683 | 55 / 42 ms | 17 / 20 ms |
| `limit=100&fields=summary` | 47,865 | 46 / 54 ms | 17 / 24 ms |
| `limit=10000`, before | 19,492,145 | 0.54 / 0.59 s | 0.40 / 0.36 s |
| `limit=10000`, after (full) | 19,492,145 | 0.41 / 0.53 s | 0.34 / 0.39 s |
| `limit=10000`, `changes` dropped only (experiment) | 12,635,018 | 0.57 / 0.42 s | 0.37 / 0.36 s |
| `limit=10000&fields=summary` | 4,390,601 | 0.48 / 0.51 s | 0.35 / 0.34 s |

The server's time hardly moves: it is the walk, not encoding. Decoding is
part of the walk: a stored row (939 bytes on average) takes 2.3 us to
decode and 3.6 us more for the id check (2.4 us re-encoding, 1.2 us
hashing), about 45 ms of one thread for the 12,481 rows a 10,000-entry log
reads. Skipping the check for rows known to have been hashed on write would
need a mark on the row that the schema does not have (a format change), so
it was left alone; hashing a plain row's stored bytes instead of re-encoding
the decoded changeset would save the 2.4 us without one. The bytes are what the client saves: `leep log -n 10000 --oneline`
took 0.36 to 0.43 s and 17 MB of memory, against 0.54 to 0.63 s and 61 MB
for the plain `leep log` and 0.59 to 0.71 s and 84 MB for `--json`.

**Path logs.** Each entry used to cost a changeset read and a root-tree read
one after another; the changeset was needed only for its parents, which the
ancestry cache usually holds. Now a path log without a filter reads a
changeset on the way only when its parents are not cached, and reads the
page's changesets and root trees afterwards in one batch each. Bodies of
12 path queries (files, directories, a path that never existed, a `follow`
log, an author filter, pages with `next`) were byte-identical to the old
server's.

| `GET /v1/log/{main}?path=...` | First, before / after | Repeat, before / after |
|---|---|---|
| `Makefile&limit=50` | 139, 102 / 99, 79 ms | 42, 29 / 5, 5 ms |
| `Documentation&limit=711` | 1.05, 1.01 / 0.86, 0.68 s | 0.36, 0.48 s / 32, 26 ms |
| `Documentation&limit=1000` (another run) | 1.78, 1.49 / 1.33, 0.94 s | 0.59, 0.42 s / 41, 41 ms |

The first request still walks the index one step at a time while it fills
the caches; repeats make no round trip per entry. `Documentation` had 711
entries in all on the 3,795-commit slice above; here `limit=711` is the
newest 711 of more than 1,000.

### Path logs of busy files

A store left by a three-hour soak: about 68,000 lands by agents on 8 modules,
79,924 generations on `main`, most index rows in derived segments. E2B, 8 CPU,
8 GB, PostgreSQL 15 and blobs on the same machine, release builds, repack off,
`--cache-bytes` 32 MiB and `--derive-cache-bytes` 64 MiB as in the soak.
`GET /v1/log/{main}?path=...`, first / second request of a new server for each
query, medians of 3 servers, all answers the same bytes:

| Query | Before | After | Statements PostgreSQL ran, first / second |
|---|---|---|---|
| one file, `limit=10000` (1,428 entries) | 3.2 / 2.3 s | 1.4 / 1.1 s | 8,750 / 5,839 -> 1,194 / 385 |
| another, `limit=1000` | 2.1 / 1.6 s | 1.0 / 0.9 s | 6,142 / 4,094 -> 891 / 370 |
| another, `limit=100` | 247 / 5 ms | 187 / 6 ms | 625 / 2 -> 329 / 3 |
| another, `limit=20` | 61 / 3 ms | 63 / 3 ms | 137 / 2 -> 137 / 2 |
| a folder, `limit=10000` (4,562 entries) | 7.2 / 4.6 s | 2.4 / 1.9 s | 19,836 / 10,713 -> 2,575 / 470 |
| the first, default caches | 3.5 / 0.06 s | 1.2 / 0.06 s | 8,750 / 2 -> 1,192 / 3 |
| the folder, default caches | 6.4 / 0.15 s | 1.9 / 0.11 s | 19,836 / 2 -> 2,559 / 3 |
| the first with an author who wrote none of it, default caches | 3.3 / 0.37 s | 1.3 / 0.09 s | 8,749 / 1,428 -> 1,194 / 79 |

A path log costs by its changes, not by the lands: about 2 ms a change before.

A file that was quiet lately and busy earlier is the hard case for reading
ahead, as the density seen so far says little about what comes. A made history
of 40,000 commits by 8 authors; the file changed in 1 of 50 of the newest
20,000 and in every one of the older ones. Default caches, first / second
request, seconds:

| Query | Before | After |
|---|---|---|
| `limit=10000` | 7.1 / 0.15 | 1.2 / 0.19 |
| `limit=1000` | 0.82 / 0.03 | 0.44 / 0.03 |
| `limit=10000` with one author (2,555 entries) | 15.4 / 7.2 | 2.0 / 1.2 |
| the same, the soak's caches | 15.6 / 10.9 | 2.5 / 2.1 |
| changed in 1 of 20 of the newest tenth and every second one before, `limit=10000` | 7.5 / 0.19 | 1.2 / 0.19 |
| 500 in a row, then 1 of 100, and so on, `limit=10000` | 8.6 / 0.23 | 1.6 / 0.21 |

The gain is where reads wait. With each database answer 1 ms late (a relay on
the same machine), medians of 2, the soak's one file took 29.7 / 19.3 s before
and 3.9 / 2.4 s after, and `limit=100` 2.0 and 0.8 s.

A log reads ahead only while the path logs, blames and searches running in the
server are at most half as many as the processors, 4 here. Clients working
through one list of requests as fast as they can, on a new server each, the
soak's caches, a made store of the soak's shape (81,666 changesets, 8 modules,
index rows in the database), medians of 9 on two machines. Mixed: one request in
18 is `limit=10000`, the others `limit=100`:

| Clients | Logs | All done after, before / after | 95th percentile of the short ones | of the long ones |
|---|---|---|---|---|
| 1 | short | 9.3 / 6.9 s | 0.15 / 0.10 s | |
| 4 | short | 7.7 / 6.0 s | 0.18 / 0.11 s | |
| 16 | short | 10.8 / 11.1 s | 0.39 / 0.39 s | |
| 64 | short | 10.9 / 11.2 s | 0.37 / 0.39 s | |
| 1 | mixed | 29.2 / 12.5 s | 0.16 / 0.11 s | 2.8 / 0.7 s |
| 4 | mixed | 18.8 / 9.3 s | 0.18 / 0.13 s | 3.0 / 0.8 s |
| 16 | mixed | 23.7 / 24.8 s | 0.37 / 0.37 s | 6.2 / 6.7 s |
| 64 | mixed | 27.5 / 26.9 s | 0.40 / 0.40 s | 7.3 / 7.2 s |

So a full server reads as before, and it does without a gain there. Read ahead
whatever the load, the mixed list was done after 16.1 s with 16 clients and 17.4
with 64, and the long ones' 95th percentile was 1.8 and 1.9 s. The slowest of
the short ones were faster too, their 95th percentile 0.32 for 0.37 s with 16
clients and 0.36 for 0.40 with 64, but their median rose from 0.10 to 0.13 s.
With the index rows in derived segments the picture is the same: mixed with 16
clients 73.6 s before, 72.8 after and 46.8 whatever the load. On the store the
soak itself left, reading ahead with 16 clients saved nothing in all (24.8 for
23.5 s) and the 95th percentile of the short ones rose from 0.34 to 0.47 s.
Which of the two a store is cannot be told from the server, and nobody who is
served well should wait longer, so a full server does not read ahead.

Where other programs take the processors it depends on the log. With 48 busy
loops on the 8 CPUs the soak's one file took 5.3 / 4.3 s before and 4.4 / 2.8 s
after (medians of 3), but the first `limit=100` of another file 0.47 s before and
1.15 s after (medians of 12; repeated, 6 and 5 ms): a read ahead works for longer
at a stretch, and a system short of processor time favors a task that sleeps
after each small read.

All of git/git (82,925 commits, default caches, index rows in the database),
first request of a new server, medians of 7: `Makefile` whole (3,804 entries)
4.9 -> 1.2 s, `builtin` `limit=10000` 11.0 -> 2.2 s, `Documentation`
`limit=1000` 1.18 -> 0.32 s, `Makefile` `limit=100` 163 -> 117 ms, with
`author=Junio` 278 -> 223 ms, `COPYING` (10 entries) 43 and 50 ms with the same
70 statements. On a server that has just read other long logs: `COPYING` 19 and
19 ms, the `author=Junio` one 69 -> 57 ms. Repeated logs cost what they did,
but for the second `Makefile` `limit=100`, 8 -> 12 ms: a read ahead does not
fill every cache the walk uses. The third takes 7 to 8 ms with both.

### First blame in stretches

The first blame of a long-lived file was still mostly round trips in a row
after the batching above: each step of the walk reads the index entry at a
changer's parent and a skiplist, and needs the step before it. Blame now
walks the first 32 steps from the tip as before, and meanwhile cuts the
first-parent chain into about 256 stretches; if the walk goes on, up to 64
stretches are walked at once below where it stopped, as separate tasks,
with their reads gathered into batched reads, and their steps are taken in
order (ARCHITECTURE.md, "Blame"). The replay splits each version into lines
and numbers them once instead of twice per diff, and reads each window of
versions while the one before is diffed.

**Measured** on all of git/git (82,513 changesets, imported with `leep-git`
into Postgres 16 in a private cluster, filesystem blobs repacked into one
167 MB pack, path history derived), `cold_queries query ... blame PATH`,
which drops all blame rows first, so every run is a first blame. Base is
main at #92. Warm: a new process with Postgres and the page cache warm;
cold: Postgres restarted and the page cache dropped. Median of three
interleaved runs, a 4-vCPU sandbox under load from other jobs (load
average 6 to 14), with a 16-step head (the 32 kept is below):

| File (first-parent changes, lines) | Warm before | Warm after | Cold before | Cold after |
|---|---|---|---|---|
| `Makefile` (1,501, 4,143) | 3.35 s | 1.18 s | 3.00 s | 1.13 s |
| `diff.c` (741, 7,860) | 1.82 s | 0.81 s | 1.92 s | 0.90 s |
| `revision.c` (504, 4,833) | 1.16 s | 0.57 s | 1.53 s | 0.83 s |
| `t/test-lib.sh` (381, 2,019) | 1.18 s | 0.55 s | 1.85 s | 1.19 s |
| `git-compat-util.h` (361, 1,144) | 0.92 s | 0.46 s | 1.50 s | 0.89 s |
| `ewah/bitmap.c` (17, 310) | 0.16 s | 0.18 s | 0.25 s | 0.32 s |
| `COPYING` (2, 360) | 0.06 s | 0.08 s | 0.09 s | 0.10 s |

With a 32-step head (cold, a separate interleaved round): `ewah/bitmap.c`
0.19 s against 0.19 s before, `Makefile` 1.84 s against 4.28 s and
`revision.c` 1.24 s against 2.31 s at a higher load. Stored blames are read
as before.

**Where the time went**, `Makefile`, cold: before, about 6,050 store calls,
nearly all single-row reads one after another (3,187 index rows, 2,053
skiplists, 677 generations), plus 48 batched blob reads. After, about 2,200
calls, most of them batches (757 index batches for 3,558 rows, 751
skiplist batches for 3,874). Each stretch's work no longer waits on the
others, so the walk is bound by what the process and Postgres can do: on
this machine about 0.85 s of CPU for the walk, half of it decoding root
trees (git/git's root directory holds hundreds of names, and each root
tree is a delta chain in the pack) and half decoding history-pack parts,
and 0.45 s for the replay, down from about 0.8 s. Steps tried along the
way, warm `Makefile`:

| Change | Time |
|---|---|
| Before | 2.9 to 3.6 s |
| 64 stretches walked 12 at a time in one task | 1.9 to 2.5 s |
| ... each stretch a task of its own | 1.5 to 2.3 s (the walk 0.9 to 1.3 s whatever the stretch count: 7,000 single-row reads a second was the limit) |
| ... reads gathered into batches | 1.3 to 1.8 s |
| ... diffs numbering lines once | 1.1 to 1.4 s (replay 0.9 to 0.35 to 0.55 s) |
| ... no read of the file at every cut up front (0.1 to 0.46 s of root trees) | 1.0 to 1.3 s |

More stretches (512, 1,024) were no faster on `Makefile` and slower on
rarely changed files, which pay a few reads per stretch: the head walk
keeps those as they were. A file whose stretches lie below its creation
stops each at its top's index entry.

All of Linux has not been remeasured; its root directory is small, so its
root trees decode faster than git/git's, and `Makefile`'s 1,800 changes
should take about what git/git's 1,501 do. What remains is CPU: decoding a
delta chain per root tree read (a `get_many` splits its hashes over tasks
that do not share decoded bases), history-pack parts, and the replay.


## Filtered log

ADR 0047. `log` with `author=` or `extra=` and no path used to test every
ancestor; it now scans 512 changesets plainly (longer while at least one in
150 matches) and continues with the `log-filter-v1` index, skipping
first-parent stretches that cannot hold a match. Measured with
`cargo run --release -p leep-server --example log_filter_profile --
<meta url> main --synth 200000 --authors 4000 --scan`: a synthetic history of
200,001 changesets in local Postgres 16 (Unix socket) on a shared 4-vCPU
machine with a load average around 8, built to be hard on the index: 24
long-lived branches, mainline merging one of them on 30% of its steps,
branches merging mainline back every ~67 commits, authors Zipf over 4,000
(`Developer 0` writes about 6.5% of changesets, `Developer 50` 0.22%), a third of changesets
carrying `agent.model` (Zipf over 8 models), `agent.session` (about 20
changesets each) and a prompt, and three rare authors only in the oldest 2%.
"First" is a fresh `Repo` (no caches), "repeat" the same query again; "scan"
is the old code (`log_scan`) on a fresh `Repo`. Every answer was checked
equal to the scan's. Limit 100 unless noted:

| Query | Matches | First | Repeat | Scan (before) |
|---|---|---|---|---|
| rare author (oldest 2%) | 2 | 0.72 s | 68 ms | 7.0 s |
| rare author, full name | 1 | 0.33 s | 59 ms | 7.3 s |
| tail author (`Developer 2000`) | 6 | 0.76 s | 0.19 s | 5.8 s |
| `author=nobody`, limit 10 | 0 | 0.14 s | 41 ms | 5.0 s |
| one `agent.session` | 12 | 0.33 s | 69 ms | 6.4 s |
| common author (`Developer 0`) | 100 | 0.12 s | 66 ms | 0.10 s |
| mid author (`Developer 50`) | 100 | 2.4 s | 0.60 s | 1.6 s |
| `--agent` (key present) | 100 | 34 ms | 30 ms | 25 ms |
| common / rare `--agent-model` | 100 | 67 / 165 ms | 63 / 165 ms | 57 / 157 ms |
| `Developer 3` and one model | 100 | 2.6 s | 0.77 s | 1.7 s |

Rare values go from a scan of the whole history to a few hundred
milliseconds cold and tens warm; frequent values stay on the scan, which
reaches the limit first. The walk visits about 20 changesets per match
(climbing and descending the levels, measured with the ignored
`profile_branchy_history` test: `Developer 50` visits 3,300 changesets for 100
matches where the scan reads 37,500), each a round trip when cold, so a
value of middling frequency, here one changeset in 450, is the worst case:
slower than the scan cold, faster once its rows are cached (64 MiB of
decoded rows and 32 MiB of skiplists per process). On this loaded machine a
cold round trip took about 1.2 ms; most of the cold time is those.

**Size and derivation.** 172 MB of rows for 200,001 changesets, 859 bytes
per changeset, plus 4,002 name rows (154 KB). The branches' back-merges are
what makes it this large: a branch's levels cover what mainline brought it,
about 1,500 changesets of other branches every 67 commits. On the same shape
in memory, 60,000 changesets take 626 bytes each. Deriving all 200,001 rows took 240 s against
Postgres (8.3 s for 60,000 in memory), mostly `merge_base` at merges. A first
version that used the side branch's own levels at merges (rather than
walking merges on the side exactly) stored 5.2 KB per changeset and skipped
almost nothing; walking each side with a merge base per nested chain took
48 s for the 60,000 in memory, and one shared walk of the first parent's
ancestors for nearby questions brought that to 8.3 s.

**Back-merges (ADR 0051).** On all of Linux the build stalled for hours at
back-merges such as "Merge tag 'v4.9-rc3' into xtensa-for-next" (30,248
changesets and 2,061 merges brought in): the side walk above made a
`merge_base` per inner merge whose branch was based long before the first
parent. Each merge is now one walk of both parents' histories, giving up
past 200,000 changesets. Measured with `cargo run --release -p leep-server
--example history_profile -- <meta url> mem:// main --releases 8 --next-back
4 --old-percent 30 --old-back 14 --direct 3 --log-filter --time-back-merges
--jobs 2`: 8 release cycles shaped like Linux's (400 subsystem branches a
cycle, 30% based on a release up to 14 cycles back, topic merges and merges
of mainline inside them, two `for-next` branches a cycle merging a release
four cycles newer back), 80,886 changesets, 14 back-merges each walking
about 80,000 changesets; local Postgres 16 over a Unix socket, 4 vCPUs, the
old code timed with a counter of its `merge_base` calls:

| | Before | After |
|---|---|---|
| One back-merge, parents derived first (oldest to newest) | 2.3 s to 35 s | 0.025 s to 0.11 s |
| The same on a fresh `Repo` (empty caches) | | 0.36 s to 1.6 s |
| `merge_base` calls for one merge's side, most | 1,423 | 0 |
| All 80,886 changesets, 2 jobs | 843 s (96/s), stalls of 40 s at 0/s | 59.5 s (1,360/s) |
| The same in memory | 549 s (147/s) | 43.8 s (1,845/s) |
| Single reads: changesets, skiplists | 451,734, 975,296 | 14, 0 |

The rows were byte for byte the old code's (all 83,856, compared in
memory). Merges of branches based many cycles back still walk the first
parent's history down to the base, about 80,000 changesets here, which is
most of what derivation now spends; past the budget such a merge stores a
superset from the branch's own levels instead.

## Path history on Linux

**The problem.** The whole Linux history (1,484,762 commits) imported into a
Postgres 16 store, blobs in one filesystem pack, on the VPS of
`docs/DEPLOY.md`: the first `last-change` started deriving the path-history
index and managed about 390 changesets a minute (19,504 in 50 minutes, the
2005-2006 commits), so about 63 hours for the whole history, at 99% of one
core and 7.25 GiB resident (`--cache-bytes 512 MiB`). All of git/git had
derived at about 1,875 a minute.

**Reproduced** on the first 21,109 commits (`v2.6.16`: 1,522 merges, one of
them with twelve parents), imported with `leep-git import`, local Postgres 16
over TCP, release builds, 4 vCPU Xeon, timed with
`cargo run --release -p leep-server --example history_profile -- <meta> <blobs> main --reset`,
which derives the index for a head and counts store calls. Profiled with
`perf` and with per-changeset timers (not kept). Causes, largest first:

- **Ancestry checks at merges.** A path changed on both sides of a merge took
  `maximal`: an `is_ancestor` per pair of ids, each a generation-ordered walk
  from one id down to the other's generation, repeated for every such path.
  The walks were 60-70% of CPU samples (`AncestryCache::get`,
  `newest_common_ancestor`, hashing ids). Single merges with 3,000-3,600 such
  paths took 7-20 s, almost all of it there; the twelve-parent merge, which
  takes `maximal` for all of its 12,063 paths, took minutes.
- **Paths visited at merges.** The extra paths were found by diffing the
  first parent's history tree against the second's, which includes every path
  mainline changed while the branch was out. Merges visited 600-6,900 paths
  each, nearly all to conclude that nothing changed.
- **Cost per visited path**, about 0.4-0.7 ms: every directory on a changed
  spine was joined from its chunks (each chunk's keyframe cloned, the patch
  applied) up to five times (cursor, rebuild, write, each parent and the
  merge base), and cost a write round trip, a read round trip per chunk not in
  the cache, and two root-tree reads per changeset.
- **Memory.** Finding the missing range kept every missing changeset decoded,
  with all its changes, until the last was derived. Changesets average 1.7 KB
  encoded on this slice and about 5 KB decoded, which is the 7.25 GiB measured
  on the 1.48 million of Linux.

**Fixes** (rows unchanged: the 265,273 rows the old code wrote for the first
16,800 changesets, 1,262 merges among them, are all among the new
derivation's 311,439, byte for byte):

- At a two-parent merge, only paths whose history at the second parent
  differs from the merge base's are visited: where they are equal, the first
  parent's entry is the answer, and an equal directory entry means an equal
  subtree.
- `maximal` at a merge answers from the history at the merge base: an id of
  one parent's set that is in the merge base's set lies behind the other
  parent and is dropped; one that is not can only lie behind the other
  parent's set at a criss-cross merge, which one walk per parent (shared by
  every path of the merge) rules out before any exact check. Octopus merges do
  the same per pair of parents. Tests check every answer against the old
  `maximal`.
- The range is found, read and written 256 changesets per round trip, keeping
  only parents (about 170 bytes per changeset, so about 250 MB for all of
  Linux) and dropping each value after its last child used it. Root trees,
  generations and parents of a window are read in one batch each, and a
  window's node rows and values are written in one `put_derived_many`, before
  each merge so it can read its merge base's value.
- A directory is joined once per changeset; writing it compares chunks with
  the parent's without joining them, a join reads all chunk rows in one batch,
  the other parents' and merge bases' trees are looked up chunk by chunk, the
  merge diff skips chunks the two trees share, and tree nodes are kept decoded
  in a 32 MiB cache (each changeset's old tree is the previous one's new tree).

| Deriving the index for the 21,109 commits | Loose blobs | Packed blobs (one pack) |
|---|---|---|
| Before, stopped after 40 minutes | about 16,800 changesets, 7.0 per second, peak RSS 256 MiB | about 17,000 changesets, 7.1 per second, peak RSS 349 MiB |
| After (two runs) | 95-103 s, **205-221 per second**, peak RSS 238-239 MiB | 94-97 s, **217-224 per second**, peak RSS 344-348 MiB |
| After, the first 16,800 | 81-83 s (about 29x) | about 82 s (about 29x) |

The old code never reached the twelve-parent merge (changeset 19,532). Peak
memory is alike on the slice because its 21,109 changesets decode to about
100 MB; it is the 1.48 million of Linux that no longer have to fit.

Store calls after, loose, the second run (packed, blob reads took 10.8 s for
the same 126,609):

| Call | Calls | Items | Time |
|---|---|---|---|
| blob `get` (tree nodes) | 126,609 | | 11.1 s |
| `get_derived` history nodes (cache misses) | 37,558 | | 8.9 s |
| `get_derived` skiplists (`merge_base`) | 35,234 | | 9.3 s |
| `put_derived_many` | 1,678 | 371,132 | 11.9 s |
| `get_changesets` | 557 | 42,218 | 1.7 s |
| the rest (merge bases' values, last merges, batched reads) | 6,422 | | 2.5 s |

Packing costs the walk little: it reads trees oldest first, and the store's
decoded-object cache resumes each delta chain from the previous version, so a
tree read averaged 83-85 us packed against 77-88 us loose. The cold full listing is
another matter (9.7 s on Linux), not addressed here.

What remained after that: the twelve-parent merge still took about 1 s and
the largest two-parent merges 0.5-0.9 s; skiplist reads in `merge_base`, one
per round trip; and a changeset still joined every chunk of each directory it
rewrote, so the cost grew with directory width.

**Wide directories.** Later Linux has 70,000-90,000 files, directories of
thousands of names (`drivers/*`, `arch/*`) and many more merges, and the full
history derived at only about 40 changesets a second there, CPU-bound in the
server. Reproduced with a synthetic history of that shape: `history_profile
--synth N` (generator in `crates/leep-derive/benches/support/wide_history.rs`)
imports 83,000 files, 12 directories of 2,000-5,000 files and 800 directories
of 52 in 42 changesets, then grows them with 8 subsystem branches that take
topic merges, merge mainline back into themselves and are merged into
mainline, so most merges carry hundreds of paths from their second parent.
6,000 changesets of it (5,860 on the head's history) derived at 80 a second
on in-memory stores and 52-55 on Postgres, against about 200 for the
narrower v2.6.16 slice. Per-phase timers and `perf` (not kept), in-memory
stores, 3,900 changesets:

| Phase | Before | After |
|---|---|---|
| Rebuilding directories (join every chunk, re-cut, compare) | 19.9 s | 3.6 s |
| First parent's entries (joins every directory on a spine) | 14.7 s | 0.6 s |
| Old and new tree lookups (decode wide tree nodes, drop them on eviction) | 13.7 s | 0.5 s |
| Merge diffs (join both sides' unshared chunks) | 5.1 s | 1.5 s |
| All of the derivation | 55 s | 8.4 s |

On Postgres the store added single `last_merge-v1` writes (one per changeset:
4.9 s on the synthetic history, 56 s on the slice), skiplist reads in `merge_base` (12,184, 4.4-5.6 s) and,
on the Linux slice, 37,558 single history-row reads (16-21 s) that missed the
64 MiB row cache.

**Fixes** (rows unchanged: every `history-tree-v3` and `history-node-v3` row of
the old and new derivations compared equal, by key and value hash, on the
synthetic history in memory and on Postgres, 137,961 rows, and on the
v2.6.16 slice, 311,439 rows):

- A directory is edited chunk by chunk (`Repo::stage_history_edit`). Chunks
  are cut after boundary names wherever they fall, so the runs of chunks
  between boundary names that hold no changed name are the base's chunks;
  only the runs that do are read and cut again, each chunk against the same
  predecessor a full rebuild picks. Tests check every edit against a full
  rebuild. The first parent's directories are looked up chunk-locally like
  the other parents'.
- Tree nodes are read as views (`TreeView`): the encoded bytes and an offset
  per entry, built in one pass without allocating, looked up by binary
  search. The directories a changeset reads are loaded a level of the tree at
  a time with the reads of a level in flight together, and the history rows
  of the other parents and the merge base a batch per level.
- Merge diffs compare split nodes a run of chunks at a time; a run of one
  chunk a side whose rows are patches on the same keyframe is compared only
  at the names the patches set. Merge diffs read a level's rows in one batch.
- Staged values (`history-tree-v3`, and now `last_merge-v1`) are found by
  later derivations in the same run, so a window's rows go in one write
  instead of a write before every merge; `last_merge-v1` is staged, and
  derived for a window from the changesets in hand before its merges ask.
- Skiplist rows read by ancestry queries are kept for the duration of one
  path-history derivation (not across derivations, so a repaired row is read
  again).
- Smaller costs: rows are encoded and hashed only when chosen, chunk lists
  are resolved by merging instead of through a map, and hash-keyed caches
  hash with a cheap mix instead of SipHash.

| Deriving the index, release builds, local Postgres 16 over TCP, blobs on tmpfs, two runs each | Before | After |
|---|---|---|
| Synthetic late-Linux shape, in memory (5,860 changesets) | 70-74 s, 80-83 per second | 14-16 s, **371-406 per second** (4.6-4.9x) |
| Synthetic late-Linux shape, Postgres | 106-114 s, 52-55 per second | 28-29 s, **201-211 per second** (3.8-3.9x) |
| v2.6.16 slice, Postgres, `last_merge-v1` derived too | 197-262 s, 81-107 per second | 89-90 s, **235-237 per second** |
| v2.6.16 slice, Postgres, `last_merge-v1` present | 153 s, 138 per second | 89 s, **236 per second** |

Peak RSS was 206-242 MiB before and after on Postgres. The machine was shared
(load 1-6), which moved the old code's runs most. Store calls after, on the
v2.6.16 slice (first run):

| Call | Calls | Items | Time |
|---|---|---|---|
| blob `get` (tree nodes, 16 in flight) | 112,731 | | 12.4 s |
| `put_derived_many` | 520 | 392,241 | 12.4 s |
| `get_derived` skiplists (`merge_base`) | 11,267 | | 4.8 s |
| `get_derived_many` history nodes | 3,202 | 44,049 | 2.2 s |
| `get_changesets` | 814 | 42,730 | 2.8 s |
| `get_derived` history nodes (cache misses) | 2,480 | | 1.2 s |
| the rest | 3,612 | | 2.3 s |

`cargo bench -p leep-derive -- derive_history` has a wide case
(`wide_merges_300_changesets`, directories of 1,000-2,000 files): 438 ms
before, 141 ms after; `1000_changesets` 56 ms before, 46 ms after; path `log`
and `last_change` queries unchanged.

What remains: CPU in the chunk edits (copying the chunks of a run and the
chunk list, about 150 refs for a 5,000-name directory, once per changed
directory), resolving list patches each time a cursor opens a directory
(not cached), skiplist reads in `merge_base` on the first meeting of each
chain (one per round trip), and the writes themselves. The row cache stays
at 64 MiB: on the slice, 256 MiB made misses vanish and derived at 241 a
second, but the whole slice's rows then fit, which says nothing about full
Linux; batching took most of the same gain without the memory. Not measured
here: the packed blob store and the full Linux history.

**Stale planner statistics.** On the full Linux database the first run of
this code derived only about 500 changesets a minute, with Postgres at 100%
CPU and the server idle. The table was last analyzed before the path-history
rows existed, so Postgres estimated a row or two for `history-node-v3`, and
answered each batched `get_derived_many` by walking all 512,000 rows of the
kind and filtering on `key`: 2.3 s per lookup. `ANALYZE derived` brought it
to 3 ms and the derivation to about 10,300 changesets a minute. The query now
takes the kind through a sub-select, which keeps the planner off the per-kind
estimate: on a local reproduction (300,000 rows of a new kind added after
`ANALYZE`) a 200-key lookup takes 1-3 ms with fresh or stale statistics,
against 191 ms before.

**Planner statistics after bulk writes** (ADR 0042). A local reproduction on
Postgres 16: `derived` with 600,000 rows of two kinds, `ANALYZE`, then 300,000
rows of a new kind with autovacuum off; `changesets` analyzed at 1,000 rows,
then grown to 300,000. Every `postgres.rs` statement was run with
`EXPLAIN ANALYZE` under custom and generic plans, stale and after `ANALYZE`.
Two misbehave on stale statistics, both with the kind estimated at one row:
the batched key lookup `kind = $1 AND key = ANY($2)` (200 keys: 530 ms
stale, 3.3 ms after `ANALYZE`), and the batch of `delete_derived_kind`, a
nested loop comparing every row of the kind with the batch (17.0 s for a
100-row batch, linear in the batch, so about half an hour for the 10,000-row
batch it uses; with fresh statistics 84 ms for 100 rows, from a heap scan
that starts at the front of the table each time). Deleting by `ctid` from
one ordered primary-key walk takes 30-50 ms per 10,000-row batch with stale
or fresh statistics and either plan. Lookups on the single-column primary
keys and range scans of `(kind, key)` keep their plans either way (0.03-4 ms).
The only `changesets` sequential scans in an import, index warming, GC,
`verify`, `backup` and `restore` of a 2,700-changeset history were batched
reads (`id = ANY` of 256 or 1,000 ids) and backup pages on that small table,
which the planner rightly scans; a 256-id batch switches to the index from
about 5,000 changesets. Statistics now follow bulk writes: migration 2
re-analyzes `derived` after 1% of it changes and `changesets` after 2%, and
`leep-git import` and `restore` run `ANALYZE` when done.

**Merges with ancestry walks per path.** On the full Linux history (Postgres
16, packed store, the code above) derivation ran at 4,400-5,500 changesets a
minute but stopped for about 30 minutes of CPU at single merges, such as
`7214dd4ea9` ("Merge branch 'work.thaw'", 2018-04: two commits on
`v4.14-rc3`, five months and 44,583 changesets behind the first parent, 35,917
files apart). `perf` showed the ancestry walks: `AncestryCache::get` from
`Reader::generations`, `Arc` clones, SipHash of ids and
`newest_common_ancestor`.

Reproduced with `cargo run --release -p leep-derive --example dag_replay`,
which replays a real commit graph (`git rev-list --parents`, fetched with
`--filter=tree:0`) with synthetic contents (1-2 of 9,216 files per commit;
merges take the other side's changes since the merge base) on in-memory
stores. The whole graph up to `7214dd4ea9` (751,193 commits) did not fit in
15 GB, so the run keeps the 119,255 commits above generation 123,457 (10,000
below the merge base) on a 3,335-changeset chain standing in for older
history. Per-merge counters (not kept) showed:

- **An exact `is_ancestor` per path at criss-cross merges.** When an id of
  one parent's set was not in the merge base's set but the other parent's
  walk reached it, `maximal` checked it against each id of the other set
  with `is_ancestor`, a walk from that id down to the first, per path. The
  slowest merge made 38,230 such calls, 394 million walk steps, and took
  582 s; 22 merges over 1 s took 897 of the run's 1,232 s.
- **A walk as deep as the oldest id asked about.** An id older than the
  merge base and not behind it (a change merged in from an old branch, kept
  newest because the merge changed nothing there, as when the same patch
  went in twice) sent the other parent's walk down to that id's generation:
  for a branch on a five-month-old base, through every changeset behind the
  base above it, which on Linux can be most of history and more than the
  ancestry cache holds. In the replay the `work.thaw` merge itself had no
  such id and took 72 ms.

Merge-base search was not the problem: one walk per merge, 38,651 changesets
for `work.thaw` (about 1 s on a cold cache, 30-60 ms warm).

**Fix** (rows unchanged): an id `x` of parent `i`'s set lies behind another
parent `j` exactly when it is an ancestor of `j`, since `j`'s set covers every
change behind `j`; the per-id `is_ancestor` checks were redundant and are
gone. Before the walk, two exact shortcuts with `m` the merge base of the two
parents: `x` not in `m`'s set is not behind `m`, so it can only be a common
ancestor outside `m`'s ancestors, which ranks below `m` by (generation, id);
an `x` ranking above `m` is answered without a walk. And if one parent's
ancestors outside `m`'s that rank below `m` are all on `m`'s first-parent
chain (`Repo::side_is_clear`, walking at most 10,000 changesets of that side,
the closer one first), there is no such common ancestor at all: a two-commit
branch on `m` settles every question in three steps, however old `m` is. The
walks also hash ids with the cheap key hash and read single fields of the
ancestry cache instead of cloning entries.

| Dag replay above, in memory, one run each | Before | After |
|---|---|---|
| Deriving 122,590 changesets | 1,232 s, 99 per second | 290 s, **422 per second** |
| Slowest merge | 582 s | 1.1 s (that one: 0.22 s) |
| Merges over 1 s | 22, 897 s in all | 2 (1.1 s and 1.0 s) |
| The `work.thaw` merge alone | 72 ms | 65 ms |

All 1,157,442 rows of both kinds were identical. The synthetic late-Linux
history with such a merge at its end (`history_profile --synth 20000
--old-base 15000 --last`) and the v2.6.16 slice were unchanged in speed,
having no such merges (memory 186 and 187 per second; Postgres 127 and 126,
the final merge 64 ms and 42 ms; slice on Postgres 246 per second both),
with identical rows (560,483 and 311,439). Criterion: the new
`derive_history_index/old_base_merge_3000_changesets` 8.8 ms before, 7.6 ms
after; other `derive_history`, `merge_base`, `log_path` and `last_change`
cases unchanged within noise (`wide_merges_300_changesets` 131 ms and
137 ms, `1000_changesets` 39 ms and 34 ms).

### Index size: packs (ADR 0045)

**The problem.** With the index complete on all of Linux, `history-node-v3`
held 25,426,370 rows and 24 GB of values (about 17 rows and 16 KB per
changeset) in a 27 GB database, against 3.8 GB for git's repository.

**What the bytes were.** `history_profile --breakdown-v3` attributes every
row to the changeset whose derivation wrote it. On the v2.6.16 slice (local
Postgres 16) and the synthetic late-Linux history (`--synth 20000 --old-base
15000`, in memory):

| | v2.6.16 slice | Synthetic |
|---|---|---|
| Node rows, value bytes | 290,330, 209.8 MB | 540,706, 300.8 MB |
| Per changeset | 13.8 rows, 9.9 KB | 27.3 rows, 15.2 KB |
| Merges | 1,522: 121 rows, 115 KB each; 83.5% of bytes | 1,930: 187 rows, 125 KB each; 80.4% |
| Other changesets | 5.4 rows, 1.8 KB | 10.1 rows, 3.3 KB |
| Bytes per changeset, p50 / p99 / max | 1.3 KB / 188 KB / 1.96 MB | 2.9 KB / 474 KB / 1.35 MB |
| Ids in `changed` / names / child addresses | 72.0% / 12.5% / 7.6% | 61.9% / 9.5% / 7.3% |
| Chunk-list addresses and names / patch bases / tags and lengths | 2.2% / 2.9% / 2.8% | 13.8% / 4.6% / 2.9% |
| Ids a merge's rows hold, distinct ids among them | 2,748, 47 | 2,570, 63 |
| Directories a changeset writes: merges / others | 124 / 4.5 | 115 / 7.5 |
| Keyframes (whole nodes, chunks, lists) | 77.7% of bytes | 61.0% |
| Rows of directories over 500 entries | 3.3% of rows, 4.8% of bytes | 29.6%, 35.2% |

The synthetic history's 15.2 KB per changeset is Linux's 16 KB; the slice
is narrower and lighter on merges. Per-row estimates from the same rows: an
id table per row 1.86x (slice) and 1.39x (synthetic), with front-coded names
1.91x and 1.44x, zstd -3 per row 1.98x and 1.47x.

**The change.** One pack per changeset of every node its derivation writes,
cut into parts of 16 KB (part 0 is the changeset's value), with ids
interned per part, nodes addressed by (writer, part, index), positional
patches, front-coded names and zstd. Variants measured on the way are in
ADR 0045.

| | v3 | v4 |
|---|---|---|
| Slice: value bytes, rows | 210.5 MB, 311,439 | **34.6 MB, 22,774 (6.1x, 13.7x)** |
| Slice: history in Postgres after `VACUUM FULL` (heap, TOAST, index) | 200.1 MB | **42.6 MB (4.7x)** |
| Slice: database after `VACUUM FULL` | 292 MB | 135 MB |
| Synthetic: value bytes, rows | 301.4 MB, 560,483 | **51.8 MB, 22,004 (5.8x, 25x)** |
| Synthetic: bytes per changeset | 15.2 KB | 2.6 KB |
| Slice: merge / other changeset | 115 KB / 1.8 KB | 13.1 KB / 0.75 KB |
| Synthetic: merge / other changeset | 125 KB / 3.3 KB | 15.3 KB / 1.2 KB |

Extrapolated to Linux (16 KB per changeset, 24 GB): 2.8 KB per changeset
and about 4 GB at the synthetic ratio, 2.6 GB at the slice's.

Derivation (release builds, rows written in one run of `history_profile
--reset`; alternating runs):

| | v3 | v4 |
|---|---|---|
| Slice, Postgres (6 runs each) | 95.5 to 120.5 s | 85.4 to 112.9 s (final build: 85.4 s against 102.0 s for v3 run beside it) |
| Synthetic, Postgres (4 runs / 2 runs of the final build) | 164.5 to 184.0 s | 167.7 to 174.0 s |
| Synthetic, in memory | 121.0 s | 162.3 s |
| Rows written (slice) | 371,132 in 437 calls, 10.8 to 12.8 s | 22,774 in 83 calls, 1.3 s |
| Peak RSS: synthetic on Postgres / slice | 239 to 241 / 209 to 217 MiB | 253 to 254 / 236 MiB |

v4 writes a sixteenth of the rows, and spends the time on encoding (each
node is costed for the patch rule and encoded again into its part) and on
cache misses, which decode a node from its part (up to 16 KB uncompressed)
and name a patch from its keyframe. In memory, where writes cost nothing,
that is 34% more time on the synthetic history; with a 512 MiB row cache
the difference was 5% (25.4 s against 24.1 s on 8,000 changesets). The row
cache now counts nodes at about their decoded size, under 96 MiB, beside
32 MiB of parts, 16 MiB of patches waiting for their keyframe and 4 MiB of
roots; v3 counted rows at twice their encoded size under 64 MiB, which
undercounted decoded rows by about 1.7x. With v4's row cache at 64 MiB the
synthetic history took 197 to 221 s on Postgres, missing three times as
often.

Queries on the slice (312 paths: 12 well-known files, 220 random files, 50
directories, 30 deleted files; 50-entry `log path=`, `last-change`, and 30
blames), each run against a freshly started server and then again warm, v3
and v4 servers alternating on one database, totals per run in seconds:

| | v3 (6 runs) | v4 (final build, 2 runs) |
|---|---|---|
| `last-change`, cold | 5.70 to 6.61 | 5.88 |
| `last-change`, warm | 5.56 to 6.26 | 6.79 to 6.91 |
| `log path=`, cold | 42.2 to 48.6 | 37.8 to 39.3 |
| `log path=`, warm | 35.3 to 41.3 | 38.2 to 40.2 |
| `blame`, cold / warm | 0.97 to 6.58 / 0.88 to 1.18 | 0.99 to 1.02 / 1.08 to 1.12 |
| `last-change` alone, cold / warm (2 runs each) | 5.64 to 5.86 / 5.77 to 6.21 | 5.58 to 5.59 / 5.08 to 5.28 |

The warm pass interleaves each path's `last-change` with the previous
path's 50-entry log, whose walk turns the caches over; asked alone,
`last-change` is as fast as v3's or faster.

All 654 response bodies were identical between the two servers, in every
one of 34 runs. A first v4
build, which decoded whole parts and read each changeset's value again for
every lookup at it, was 50 to 80% slower on `log`; decoding only the node
asked for (parts carry node lengths) and caching each changeset's root
closed that.

Criterion (`cargo bench -p leep-derive -- 'derive_history|log_path|last_change'`,
in-memory stores, so encoding and decoding without the writes they save):

| Case | v3 | v4 |
|---|---|---|
| `log_path_filter_10k_history/index/limit_10` | 23.8 us | 17.3 us |
| `log_path_filter_10k_history/index/limit_1000` | 7.48 ms | 8.47 ms |
| `log_path_filter_10k_history/index/rare_path` | 26.6 us | 18.9 us |
| `last_change_10k_history/d0/f` | 1.66 us | 1.39 us |
| `derive_history_index/1000_changesets` | 47.8 ms | 53.0 ms |
| `derive_history_index/wide_merges_300_changesets` | 146 ms | 157 ms |
| `derive_history_index/old_base_merge_3000_changesets` | 8.57 ms | 8.73 ms |

## Parallel derivation

ADR 0050. Derivation of a missing range runs changesets whose parents are
done side by side, `jobs` at a time, and stores rows in an order that keeps
each after its parents. Measured on the synthetic late-Linux history
(`history_profile --synth 20000 --old-base 15000`: 19,777 changesets on
`main`, 20,045 stored) in a local Postgres 16 (TCP on 127.0.0.1) with
filesystem blobs (loose objects), release builds, on a 4-vCPU, 16 GB VM that
another workload shared throughout (load average 1.2 to 5 before each run,
mostly 2 to 3, so about two cores were free). "Serial" is the build before
the change (`d9150a4`). Every run's rows were dumped (`--dump`, or
`history_profile ... --dump` after a `rederive`) and compared with the serial
build's: all identical.

**Deriving** (`history_profile <meta> <blobs> main --reset --jobs N`, two
alternating rounds; `history-tree-v4`, 19,777 changesets):

| | Wall, round 1 / 2 | Changesets/s | Peak RSS |
|---|---|---|---|
| Serial | 160.3 / 127.9 s | 123 / 155 | 246 / 252 MiB |
| 1 job | 123.0 / 114.3 s | 161 / 173 | 361 / 366 MiB |
| 2 jobs | 70.5 / 67.9 s | 280 / 292 | 312 / 325 MiB |
| 4 jobs | 59.0 / 65.6 s | 335 / 302 | 331 / 329 MiB |
| 8 jobs | 63.1 / 61.3 s | 313 / 323 | 322 / 324 MiB |

The final build, once more on a quieter machine (load average 1.4): one job
127.3 s, four jobs 52.3 s (378 a second, 2.4 times one job), rows again
identical.

The work is CPU-bound in the process: with one job it kept 0.92 cores busy
(99.8 s user and 17.2 s system over 127.5 s), with four 1.98 cores (119.9 s
and 17.9 s over 69.5 s), which was what the other workload left. Past two
jobs the gain stopped where the idle cores ran out, and CPU time per
changeset rose by 18% at four jobs. One job beats the serial build by the
read-ahead (changesets and their prepared inputs a window ahead, writes in
flight while the next window derives).

Peak memory is about 100 MB above the serial build's at any number of jobs,
and most of it is the allocator: with `MALLOC_ARENA_MAX=2` the peaks were
276 MiB (1 job) and 270 MiB (4 jobs), but four jobs then took 100 s instead
of 60 to 65, contending for the allocator. An allocator built for threads
(jemalloc, mimalloc) is the next thing to try for both memory and the 18%.

`log-filter-v1` on the same history (`--log-filter`), which spends its time
on round trips (5 s of user time in 12.8 s with one job):

| | 1 job | 2 jobs | 4 jobs | 8 jobs |
|---|---|---|---|---|
| Wall | 12.8 s | 8.0 s | 6.4 s | 6.5 s |
| Peak RSS | 81 MiB | 82 MiB | 89 MiB | 93 MiB |

**`repair rederive`** (`leep-server repair rederive --kind history-tree-v4`,
every stored changeset, which also recomputes `generation`, `skiplist` and
`root_tree`; one run each):

| | Rows stored (recompute and compare) | From scratch (after `repair drop`) | `--missing`, from scratch |
|---|---|---|---|
| Serial | 380.2 s (53/s), 249 MiB | 411.4 s (49/s), 247 MiB | (no such flag) |
| 1 job | 290.3 s, 349 MiB | | 131.9 s, 359 MiB |
| 2 jobs | | | 81.2 s, 319 MiB |
| 4 jobs | 131.0 s (153/s), 317 MiB | 144.1 s (139/s), 312 MiB | 67.9 / 70.8 s (295/s), 333 MiB |

The serial rederive's 49 to 53 changesets a second is the 45 a second seen
on all of Linux. With four jobs the full pass is 2.9 times faster. A build
of a missing index is faster again with `--missing`, which derives through
`derive` (the warmer's path, which batches its reads and stages its writes)
instead of recomputing, reading back and comparing each row: six times the
serial rederive. For `log-filter-v1` from scratch: serial rederive 121.6 s,
one job 60.5 s, four jobs 23.1 s, four jobs with `--missing` 9.9 s, all
with the serial build's rows.

**Kill and resume.** `rederive --missing --jobs 4` killed with SIGKILL after
30 s had stored 10,007 of the 20,045 rows; run again, it derived the other
10,038 in 60.6 s. A full `rederive --jobs 4` killed after 70 s had stored
8,678; the next run found those right and wrote the other 11,367. Both ended
with every `history-tree-v4` and `history-node-v4` row (22,291) identical to
the serial build's. In memory, `fault_tests::parallel_derivation_under_faults_stores_rows_after_their_parents`
injects store failures into four-job derivations of both kinds and checks
after every failed attempt that each stored row has its parents' rows and
the fault-free value.

**On a large machine.** The gain follows the free cores: on Linux, where
the serial `rederive` ran at about 45 a second (nine hours), `rederive
--missing --jobs N` derives at the warmer's rate times about the idle
cores, with memory near one job's. Not yet measured on Linux.

## Hot chain rate

ADR 0058, section 8. Lands rebase, so a ref that agents land on is a
first-parent chain one changeset wide, and ADR 0050's wavefront has nothing
to run beside anything else on it. However many jobs or indexers there are,
one ref's `history-tree-v4` grows at the rate one derivation follows its own
chain. The design review first estimated that rate from whole-history
builds: 15.6 ms a changeset in the soak run, about 40 a second on Linux.
Those builds are dominated by merges, cold caches and competing requests.
`crates/leep-server/examples/chain_rate.rs` measures the case that matters
instead. It builds a synthetic history (`wide_history.rs`) shaped like
git/git's tree (4,335 files: directories of 450, 725 and 1,000 files and 48
small ones) or late Linux's (83,420 files, 12 directories of 2,000 to 5,000).
Each base has 2,000 changesets after the import, with branches and merges,
and its index is derived first, which warms the caches as a running
indexer's are. It then grows two chains of 2,000 changesets off the head.
Each changeset edits 1 to 3 existing files, 30% of them in a wide directory,
as an agent's land does. It times three derivations:

- **follow:** each changeset of the first chain derived as soon as it
  exists, one at a time. An indexer keeping up.
- **catch-up:** the second chain derived in one derivation of its tip. An
  indexer that fell behind.
- **log filter, follow:** `log-filter-v1` over the first chain, one at a
  time.

```sh
cargo run --release -p leep-server --example chain_rate -- \
  postgres://localhost/chain file:///var/tmp/chain/blobs --shape linux --base 2000 --chain 2000 [--jobs N]
```

Local Postgres 16 over TCP (`fsync` off), filesystem blobs, release build. A
4-vCPU VM shared with other builds (load average 3.3 to 8.3 during the
runs). One run per row, a fresh database each. CPU is the whole process's
user and system time per changeset; on `mem://` that includes the store's
work.

| Store, shape, jobs | History, follow | History, catch-up | Log filter, follow |
|---|---|---|---|
| Postgres, git/git-shaped, 4 | 158/s (6.3 ms wall, 2.9 ms CPU, 8 trips) | 434/s (2.3 ms, 1.3 ms CPU, 2 trips) | 155/s (6.5 ms, 1.8 ms CPU) |
| Postgres, git/git-shaped, 1 | 176/s (5.7 ms, 3.2 ms CPU) | 425/s (2.4 ms, 1.6 ms CPU) | 234/s (4.3 ms, 2.1 ms CPU) |
| Postgres, Linux-shaped, 4 | 192/s (5.2 ms, 3.5 ms CPU) | 459/s (2.2 ms, 1.8 ms CPU) | 244/s (4.1 ms, 1.9 ms CPU) |
| Postgres, Linux-shaped, 1 | 182/s (5.5 ms, 3.2 ms CPU) | 384/s (2.6 ms, 1.9 ms CPU) | 262/s (3.8 ms, 1.9 ms CPU) |
| memory, git/git-shaped, 4 / 1 | 1,340 / 1,334/s (0.6 ms CPU) | 2,285 / 1,959/s (0.4 ms CPU) | 18,977 / 4,164/s |
| memory, Linux-shaped, 4 / 1 | 897 / 941/s (0.9 ms CPU) | 1,123 / 1,144/s (0.8 ms CPU) | 3,975 / 3,670/s |

**Caveat.** These are synthetic histories, with Postgres at `fsync` off and
1 to 3 files per changeset, each figure from a single run on a loaded VM.
They bound the shape of the answer, not the numbers for a real repository.
Every place that quotes them points here.

What it says:

- **A chain indexes at 160 to 460 a second on Postgres** (synthetic). That is 3 to 10
  times the estimate from whole-history builds. A linear agent changeset
  touches a few paths and no merge, so its row is a handful of spine
  edits. CPU per changeset is 0.4 to 0.9 ms in memory and 1.3 to 3.5 ms
  against Postgres (the client's encoding and decoding included). The
  Linux shape costs about 1.5 times the git/git shape in memory, and the
  same against Postgres, where round trips dominate.
- **Following is round-trip bound.** One changeset at a time makes 8 store
  round trips: the row check, the missing walk's batched reads, the
  changeset, its prepared inputs, the write. Catching up makes 2 per
  changeset, because reads and writes are batched 256 changesets at a time
  (ADR 0050). So an indexer that derives the newest head once per pass,
  as the warmer does since ADR 0058, runs at the catch-up rate whenever
  lands arrive faster than one per pass.
- **Jobs do not help on a chain.** One job and four give the same rate
  within noise, as the wavefront predicts. The read-ahead and write
  batching are what make catch-up fast.
- **Against one ref's land ceiling.** ADR 0056 puts that ceiling at about
  200 to 250 lands a second. On these synthetic chains, catch-up at 380 to
  460 a second keeps up with it on both shapes, with no format change and
  no second indexer. Whether a real history does is the open question
  below. Follow
  alone at 160 to 190 a second would not, but a 250 ms pass at that land
  rate always has 50 or more changesets to catch up. The log filter is
  cheaper in CPU and bound by the same round trips.
- **Not yet measured:** a real history's chain (contents and directory
  shapes from git/git and Linux rather than synthetic ones), changesets
  touching many files, and a chain indexed while a swarm loads the same
  Postgres. The next step in ADR 0058, section 8, is directory-dataflow
  derivation, which spreads one chain over cores. It only matters if one of
  those cases falls below the land rate.

### Finding the missing range (ADR 0077)

Measured 2026-11-02. The 2 round trips per changeset of catch-up above
were mostly `derive_range` finding the gap: one row read and one changeset
read per changeset of a linear chain, all before the first derivation.
ADR 0077 lists the chain down the skiplists instead, a level per batched
read. `crates/leep-server/tests/warm_catch_up.rs` builds a 500-changeset
indexed base and a linear gap on top of it on Postgres, then derives the
history index for the head from a cold handle in the index lane, as the
warmer does:

```sh
LEEP_TEST_POSTGRES_URL=postgres://... LEEP_CATCH_UP_GAP=4000 \
  cargo test --release -p leep-server --test warm_catch_up -- --ignored --nocapture
```

Local Postgres 16 over a Unix socket, in-memory blobs, release build, a
4-vCPU VM, one run per row. "Before" is the same build with the chain walk
turned off, which is the old frontier walk.

| Gap | Before | After |
|---|---|---|
| 4,000 | 1,548/s, 8,083 reads, first write after 1.92 s | 4,998/s, 138 reads, first write after 0.14 s |
| 8,000 | 1,542/s, 16,131 reads, first write after 3.73 s | 4,484/s, 226 reads, first write after 0.24 s |

- **Reads fall from 2 per changeset to about 0.03.** Finding the range
  took 8,064 reads at a gap of 4,000 and 118 after; the rest are the
  wavefront's batched changeset reads and the derivations' own.
- **The time to first write is the lag the warmer adds on top of
  deriving.** Each round trip here costs about 0.24 ms; under the swarm's
  load Postgres answers far slower, so the old walk's cost grew with the
  gap and the load together, which is how the index fell 3,900 changesets
  behind at 2,000 agents. Not yet re-measured in the swarm.
- **Derivation itself is unchanged**, about 6,000 changesets a second for
  these one-file changesets once the range is known.

## Garbage collection

`leep-server gc` phases timed with
`cargo run --release -p leep-server --example gc_profile -- <meta> <blobs> [condemn|collect|both] [--full] [--commits N]`,
which wraps both stores to count calls and runs with a zero fence (scratch
stores only). Local Postgres 16 over a Unix socket, filesystem blob store,
4 vCPU Intel Xeon @ 2.10GHz, release build. "Before" is the build of main
before ADR 0033; "incremental" is a run after a previous run, with 10 new
changesets stored first (`--commits 10`, each changing one file three
levels deep).

First 3,795 commits of git/git (11,735 objects):

| | condemn | collect | store calls (condemn + collect) |
|---|---|---|---|
| Before | 2.5 s | 4.5 s | 12,552 + 24,287 |
| First run after the change (walks everything, writes the record) | 1.46 s | 0.54 s | 4,990 + 34 |
| Incremental, nothing new, loose | 0.69 s | 0.61 s | 34 + 34 |
| Incremental, 10 new commits, loose | 0.95 s | 0.55 s | 104 + 34 |
| Incremental, 10 new commits, packed | 0.17 s | 0.10 s | 34 + 34 |
| `--full`, loose | 1.28 s | 1.36 s | 5,016 + 5,028 |

First 20,967 commits of git/git (70,323 objects; imported with `leep-git
import`):

| | condemn | collect | store calls (condemn + collect) |
|---|---|---|---|
| Before, loose | 18.2 s | 29.7 s | 75,085 + 145,408 |
| Before, packed | 24.5 s | 34.6 s | 75,135 + 145,498 |
| First run after the change, loose | 10.8 s | 3.3 s | 33,306 + 186 |
| Incremental, 10 new commits, loose | 3.4 s | 3.3 s | 274 + 186 |
| Incremental, 10 new commits, packed | **0.95 s** | **0.71 s** | 268 + 186 |
| `--full`, loose | 9.4 s | 9.7 s | 33,315 + 33,386 |
| `--full`, packed | 14.9 s | 16.0 s | 33,345 + 33,416 |

Where the time went before (20,967 commits, loose, condemn): 4.7 s in one
`get_changeset` per changeset, 4.4 s in one root-tree `get_derived` per
changeset, 2.3 s reading 33,057 tree nodes, 2.8 s listing blobs, the rest
decoding and hashing tree nodes. Collect repeated the mark and added one
`get_derived` per blob for its condemnation row (91,290 calls, 16 s). Packed,
tree node reads cost more (delta chains), so the full mark is slower.

After: an incremental run makes one call per 1,000 changesets listed, one
batched row read per 1,000 changesets and per 1,000 blobs, and two reads per
new tree node on a changed path (the node and its entries' rows). What is
left grows with the store, not with history walked: the blob listing (about
40 us per loose object, mostly a `stat`, or 7 us per packed object) and the
batched row reads (about 5 us per object). On the 82,500-commit git/git
(326,731 objects) that projects to a few seconds per phase packed, against
about 4 minutes per GC before. The first run after the change still walks
everything, faster than before because changesets and root trees are read in
batches of 1,000 (ADR 0030), and writes one `gc-mark-v1` row per referenced
object and changeset (91,290 rows, about 1 s).

### Marks as segments (ADR 0103)

Measured on corpora A (Leep's history, Git 4.84 MB) and B (A plus 2,000
single-file edits, Git 6.58 MB): import, a server with default flags (its
background work run within seconds) until nothing changes, stop, then
`leep-server gc --grace 0 --fence 0s --unsafe-no-fence`; local Postgres 16
and SQLite, filesystem blob store, 4 vCPUs, release builds of a59002b
("before") and this change ("after"). Database bytes are above an empty
database on Postgres (`pg_database_size`) and pages in use on SQLite
(`dbstat`, the WAL included).

| Corpus, backend | Before: all storage after GC (x Git) | GC bookkeeping before | After (x Git) | GC bookkeeping after |
|---|---|---|---|---|
| A, Postgres | 15.28 MB (3.16x) | 6,896 rows, +1.15 MB database | 14.41 MB (2.98x) | 0.22 MB of segments, +0.08 MB database |
| A, SQLite | 13.04 MB (2.69x) | +0.76 MB | 12.50 MB (2.58x) | 0.22 MB, +0 |
| B, Postgres | 25.96 MB (3.95x) | 18,472 rows, +3.07 MB database | 23.54 MB (3.58x) | 0.59 MB of segments, +0.08 MB database |
| B, SQLite | 22.25 MB (3.38x) | +2.04 MB | 20.78 MB (3.16x) | 0.59 MB, +0 |

A `gc-mark-v1` row took 166 bytes on Postgres and 110 on SQLite; a mark in
a segment takes 32 (plus 33 bytes a segment; one segment here, since a
single run marks everything). The 0.08 MB on Postgres is the manifest row's
pages.

Per land, over 400 CLI lands of corpus C on top of A (as in "Blob trigram
patches and retention"), then one `gc`: the lands themselves write no mark,
so the database grows the same (11,448 and 11,428 bytes a land on Postgres,
10,772 and 10,711 on SQLite). The `gc` after them walked the 400 changesets
and marked 2,800 new objects: before, 10,096 rows, +524 KB on Postgres
(1,311 bytes a land) and +352 KB on SQLite (881 a land); after, one new
segment of 102 KB (256 bytes a land) and no database growth.

GC pass time, condemn and collect (seconds; three runs of each, two of
`--full`): "first" is a run with the record removed, so it walks
everything and writes it; "incremental" a run with nothing new.

| Corpus, backend | first, before / after | incremental, before / after | `--full`, before / after |
|---|---|---|---|
| A, Postgres | 0.27 / 0.24 | 0.12 / 0.10 | 0.30 / 0.26 |
| A, SQLite | 0.42 / 0.23 | 0.13 / 0.09 | 0.65 / 0.26 |
| B, Postgres | 0.84 / 0.70 | 0.25 / 0.20 | 1.30 / 1.13 |
| B, SQLite | 1.32 / 0.79 | 0.32 / 0.20 | 2.44 / 1.30 |

After the 400 lands above, the incremental `gc` took 0.83 s before and
0.62 s after on Postgres, 0.67 and 0.46 s on SQLite (one run each). Writing
one segment costs one blob write and one row instead of a row per mark,
and a run reads the segments once into memory (32 bytes a mark) instead of
a batched row read per page of changesets, blobs and tree entries.

Lookups are not free at scale: each binary-searches every trusted segment
until one holds the hash, so a miss probes them all, about N/cap capped
segments (cap 4 Mi marks) plus about log2(cap) smaller ones. On A and B
that is one or two segments. At 10 million marks it is about 25 probes,
at a billion about 250 (some 5,500 comparisons, a few microseconds), and
condemn makes one lookup per stored blob, so a billion-object store would
spend hours a pass on lookups alone. ADR 0103 ("Cost") names the fix if
stores get there: a merge join against the hash-ordered listings, or one
merged index, needing no format change.

### Derived segments (ADR 0104)

Measured like "Marks as segments" above: corpora A (Leep's history, 231
changesets, Git 4.84 MB) and B (A plus 2,000 single-file edits, 2,231
changesets, Git 6.58 MB) imported, a server with default flags (its
background work run within seconds) until nothing changes for 30 s, stop,
`gc --grace 0 --fence 0s --unsafe-no-fence`, measure, then `VACUUM FULL`
(Postgres) or `VACUUM` (SQLite) and measure again. Release builds of
3538b12 ("before") and this change in `--derived-segments retire` with its
waits cut ("after"; a production server waits 10 minutes before sealing a
quiet store this small and before deleting rows). Local Postgres 16 and
SQLite, filesystem blob store. Database bytes are above an empty database:
`pg_database_size` on Postgres, pages in use on SQLite after a WAL
checkpoint. All storage is database plus blob store.

| Corpus, backend | Before: after `gc` / after vacuum (x Git) | After: after `gc` / after vacuum (x Git) | Change after vacuum |
|---|---|---|---|
| A, Postgres | 14.12 / 11.40 MB (2.36x) | 14.11 / 11.06 MB (2.28x) | -0.34 MB |
| A, SQLite | 12.32 / 12.06 MB (2.49x) | 12.06 / 11.72 MB (2.42x) | -0.34 MB |
| B, Postgres | 23.07 / 19.09 MB (2.90x) | 23.35 / 15.87 MB (2.41x) | **-3.22 MB** |
| B, SQLite | 20.61 / 19.15 MB (2.91x) | 18.45 / 15.86 MB (2.41x) | **-3.29 MB** |

- The two kinds took 2.82 MB of key and value bytes on B (2,231 rows each:
  `skiplist` 977,832, `history-tree-v4` 1,839,483) and 0.31 MB on A. After,
  one segment each: B 193,092 bytes of data blob plus its index, the blob
  store growing 0.27 MB packed (the design's model said 0.27 MB); A 48,535
  bytes of data, +0.06 MB. The manifest row is 155 bytes.
- **Per changeset, settled:** 1,264 bytes of rows (plus about 130 of
  Postgres row and index overhead) become about 120 bytes of segment on B,
  and 1,346 become about 250 on A, whose history is short and merge-heavy.
  The storage size guard's 120 changesets take 57 bytes a changeset against
  538 of rows.
- **Before the vacuum** Postgres keeps the deleted rows' pages (23.35 MB on
  B; the 0.28 MB more than before is the segment), and later rows reuse
  them; SQLite counts them free at once (18.45 MB, -2.15). The rows of a
  store that seals as it grows never pile up, and an upgraded store gets
  the space back with `VACUUM FULL derived` (or `pg_repack`) once `retire`
  has run.
- In mode `build` (the default) nothing is deleted: the store grows by the
  segments, 0.06 MB on A and 0.27 MB on B, until an operator sets
  `retire`.
- Lands are untouched (`skiplist` is still written with the changeset and
  `history-tree-v4` by the warmer); see the perf-ratio run below. `budget_tests` measures a create on a sealed and
  retired store at the same 13 metadata calls as on rows, plus 2 blob
  reads (the index and data blob, once per process).
- `scripts/perf-ratio.sh` against 3538b12 (two A B A B runs on this
  shared 4-core box): statements per land 1.01x to 1.07x (swarm, its land
  pool and land-bench), DB bytes per land 1.00x, lands/s 0.92x to 1.21x.
  The first run failed one wall-time check on a single outlier (swarm
  create p99 63.5 ms in one B run against 9 to 11 elsewhere), the second
  passed all 23 checks (create p99 15.5 and 21.4 ms against 224.5 and
  786.1); a fresh server in mode `build` seals nothing during the bench.
- A cold read of a sealed key reads its segment's data blob once per
  process: B's whole history is one 193 KB blob, read in about a
  millisecond from the filesystem; a hit then decompresses one 64 KiB block
  (about 0.1 ms) and is cached.

### Derived segments, family changeset-v2 (ADR 0105)

Measured like "Derived segments (ADR 0104)" above, on a reconstruction of
corpus B (Leep's history at 89fb9ad plus 2,000 one-file edits made by a
script, 2,231 changesets, Git 6.35 MB after `git repack -adf`), release
builds of f3588f2 ("before", ADR 0104 in `retire`) and this change
("after", both families in `retire`), local Postgres 16 and SQLite,
filesystem blob store; `VACUUM FULL` / `VACUUM` after the last `gc`.

| Backend | Before (x Git) | After (x Git) | Change |
|---|---|---|---|
| Postgres | 15.85 MB (2.50x) | 14.33 MB (2.26x) | -1.53 MB |
| SQLite | 15.87 MB (2.50x) | 14.69 MB (2.31x) | -1.17 MB (1,173,213 bytes) |

- Against ADR 0104's Git figure for B (6.58 MB), 2.41x becomes 2.18x on
  Postgres. The ≤2x target (judged in `retire` after `VACUUM FULL`) needs
  the code search rows too (ADR 0105, Stage B).
- The four kinds' rows (2,231 each; `log-filter-v1` 149 bytes a row) took
  about 1.65 MB on Postgres (the `derived_breakdown` example's estimate,
  with row overhead);
  after, one segment of 158,596 bytes (77,007 of index, 81,589 of data, 71
  bytes a changeset), of which the root trees (73.6 KB under zstd) and the
  key index are nearly all. Generations and last merges compress to about
  one byte a row in generation order.
- Statements: the same per operation (both manifests ride on the first
  batched read; `budget_tests` "create sealed" 13 metadata calls), plus two
  blob reads per process for the second family's segment. A single-row
  read's miss refreshes the manifests with one single-row read per family
  (two statements, at most once a minute per process), where ADR 0104 read
  one.
- Breakdown and candidate encodings: `cargo run --release -p leep-server
  --example derived_breakdown -- <meta url> <blob url>` (ADR 0105, "Stage
  0", has the table).

### Derived segments, family content-v1 (ADR 0106)

Measured like the section above (corpus B reconstructed, Git 6.35 MB after
`git repack -adf`; ADR 0104's figure 6.58 MB): import, a server with
default flags until nothing changes for 30 s, `gc --grace 0 --fence 0s
--unsafe-no-fence`, then a server in `retire` with
`--derived-segments-retire-families all` and its waits cut until the rows
are gone, `gc` again, `VACUUM FULL` (Postgres) or `VACUUM` (SQLite).
Release builds of 784bed6 ("before", ADR 0105, both changeset families
retired) and this change ("after", every family retired), the same day on
the same 4-vCPU host. Database above an empty one plus blob store:

| Backend | Before | After | Change | x 6.35 MB | x 6.58 MB |
|---|---|---|---|---|---|
| Postgres | 14.31 MB (7.23 db + 7.07 blobs) | 12.04 MB (2.34 + 9.69) | -2.27 MB | 2.25x -> 1.90x | 2.17x -> 1.83x |
| SQLite | 14.69 MB (7.62 + 7.07) | 12.48 MB (2.79 + 9.69) | -2.21 MB | 2.31x -> 1.97x | 2.23x -> 1.90x |

- The 802 blob rows and 104 directory filters of the head (4.23 MB of key
  and value bytes, about 4.4 MB with Postgres overhead) became 4 segments
  of 2.62 MB (2.59 MB of data, about 32 KB of key index), 2.89 KB a key.
  The import indexes only its head, so every row was whole and live; the
  `derived` table keeps only rows that are not pure functions (claims,
  importer maps, manifests).
- Block size and level, measured on the same rows (zstd output, key order):
  64 KiB at level 9 3.02 MB (the other families' setting; a first build of
  this change took B to 12.34 MB on Postgres, 12.77 MB on SQLite, 2.01x of
  6.35 MB), 256 KiB at 17 2.90 MB, 512 KiB at 17 2.82 MB (chosen), 1 MiB at
  17 2.62 MB. The walk's order, which puts a directory beside its
  subdirectories, gained a little more (2.59 MB of data in segments).
- The default mode, `build`, keeps every row and adds the segments: B grows
  by 2.6 MB of blobs until `retire`.
- Corpus B is imported, so only its head is indexed and every search row
  is whole: the figures above do not show a store whose lands the warmer
  indexed one by one. **Land-driven corpus**: the same history (Git 6.35
  MB), Leep's history imported to 89fb9ad and the 2,000 edits imported
  five at a time (400 heads) while a server's warmer indexed each head,
  then the same `retire`, `gc` and `VACUUM FULL`, Postgres:

  | | 784bed6 | This change |
  |---|---|---|
  | Search rows, key and value bytes (directory filters 5.27 MB, blob rows 2.58, blob keyframes 2.10, directory keyframes 1.84) | 11.80 MB, rows | 8 `content-v1` segments of 5.60 MB |
  | Database above an empty one | 16.68 MB | 2.46 MB |
  | Blob store | 18.01 MB | 24.46 MB |
  | All (x Git) | 34.69 MB (5.46x) | 26.92 MB (4.24x) |

  Every head is inside the 14-day window, so every row is live and sealed
  (patches and keyframes compress to under half: successive versions'
  rows repeat each other). The blob objects alone take 18 to 23.5 MB
  between runs (the automatic delta repack's timing): imports of five
  commits are not deltified as one whole import is, and that, not search,
  keeps this store over twice Git.

**Search latency** (20 literal queries, limit 100, on B's head over HTTP;
a fresh server with passes and retention off each run, round 1 cold,
rounds 2 to 4 warm; four runs each, milliseconds; Postgres):

| | Round 1 p50 / p99 | Warm p50 / p99 |
|---|---|---|
| Before (search rows as rows) | 10.0-11.2 / 91.4-109.2 | 7.5-8.2 / 22.9-26.7 |
| After (rows retired, read from segments) | 8.0-9.6 / 84.4-92.9 | 6.5-7.3 / 21.7-25.2 |

A cold server reads each touched data blob whole (at most 1 MiB, four on
B) instead of one batched row read per directory, and decompresses 512 KiB
blocks; on a filesystem blob store that costs nothing measurable, and the
warm path is served from the block cache (`--derive-cache-bytes`
unchanged). On an object store each data blob read is a request (50 to 150
ms): ranged reads are the follow-up before large object-store deployments
retire this family.

### Merged segment index

A derived segment lookup used to walk the family's live segments newest
first, one binary search each. `derived_segments::merged` keeps one index
per family in memory instead (nothing persisted): the segments published
since the last fold (at most 8, or 65,536 keys), searched one by one, then
levels of sorted runs of 16-byte entries (the key's first 8 bytes, a slot,
the key's place in its segment) growing by 8 times, each with a bucket
table on the top bits so a probe touches a few entries. The newest copy is
chosen at lookup by each slot's place in the manifest, so a merged segment
the compactor puts mid-order rewrites no run. Bounds aimed at (in the
module's doc comment): a publish of `s` keys costs `O(s log s)` plus
`O(s * 8 * L)` entry moves amortized, `L` the levels (about 4 at 160
million keys); a retire or broken slot `O(segments)`, plus a run rewrite
once half its entries are dead (off the async workers, like a fold); a lookup at most 8
binary searches plus one probe per level.

`cargo bench -p leep-derive --bench segment_index`: families of 256-key
segments (10,000 segments of 16,384 keys would not fit in 8 GB), lookups of
the generation column, publishes of 16,384-key segments. 8 vCPU, 8 GB
sandbox, release build. "Walk" is the lookup before this change.

| Segments x keys | find hit | walk hit | find miss | walk miss |
|---|---|---|---|---|
| 10 x 256 | 70 ns | 335 ns | 16 ns | 513 ns |
| 100 x 256 | 97 ns | 3.34 us | 20 ns | 6.54 us |
| 1,000 x 256 | 171 ns | 80.8 us | 26 ns | 233 us |
| 10,000 x 256 | 570 ns (457 to 702) | 1.86 ms | 29 ns | 3.81 ms |
| 10 x 262,144 | 268 ns | 4.55 us | 28 ns | 8.37 us |

A miss is flat: it reads one bucket and finds no entry. A hit at 10,000
segments costs about twice one at 10 segments holding as many keys (the
last row, 2.6 million keys either way): past the probe, a hit reads the
winning segment's own structures (its `Live`, index header, column vector,
key, ordinal, presence bitmap and block directory) to build the
location, and with 10,000 segments the headers are cold where with 10 they
stay in cache. The 70 ns at 10 x 256 is everything in L1 and L2.

| Segments | publish of 16,384 keys, mean (criterion) | mean / worst of 200 in a row | retire 16,384 keys | broken slot | cold build |
|---|---|---|---|---|---|
| 10 x 256 | 2.41 ms | 2.45 / 20.9 ms | 2.0 us | 0.28 us | 74 us |
| 100 x 256 | 2.41 ms | 2.57 / 22.2 ms | 18 us | 1.6 us | 1.07 ms |
| 1,000 x 256 | 3.46 ms | 3.56 / 28.6 ms | 183 us | 15 us | 11.9 ms |
| 10,000 x 256 | 5.02 ms | 4.98 / 21.7 ms | 2.52 ms | 255 us | 189 ms |
| 10 x 262,144 | 2.29 ms | 2.24 / 16.9 ms | 2.0 us | 0.29 us | 172 ms |

A publish costs about sorting its own keys (1 to 2 ms for 16,384) plus its
share of level merges; the worst single one is a merge into a larger
level. It runs off the async workers (`spawn_blocking`) while readers keep
the previous snapshot. A retire or a broken slot copies the slot table,
linear in segments; the next update after enough of a run died rewrites
that run, off the async workers.

Memory: the segment indexes hold 40.4 bytes a key (sorted keys, ordinal
maps, presence bitmaps, block directories); the merged index adds 17.3 to
17.9 (16 for the entry, 1 to 2 for the bucket table, the rest per slot),
58 bytes a key for the family, the baseline for dropping the per-segment
key arrays. The gauge `leep_derived_segment_merged_bytes` reports it per
family beside `leep_derived_segment_index_bytes`.

The rank of a value inside its block is now counted by popcount over the
presence bitmap instead of bit by bit.

On a real store: `leep-soak --sqlite --keep-data --duration 7m --think 1s`
with this change's binaries left 26,626 changesets (13,705 on `main`, 298
refs, 762 live segments: 127 `changeset-v1`, 123 `changeset-v2`, 512
`content-v1`, every segmented row retired). `leep-server verify --full
--rehash` on fresh copies of it, one at a time on the quiet 8 vCPU sandbox:

| | Before (main `962cfae`) | After |
|---|---|---|
| `verify --full --rehash` | 85 min 23 s, 0 problems | 41 min 34 s, 0 problems |
| Peak RSS | 555 MiB | 549 MiB |
| Segment indexes, `changeset-v1` + `changeset-v2` (gauge) | 2.21 MB, 83 bytes a changeset | the same, plus 0.98 MB merged: 120 bytes a changeset |
| Segment indexes, `content-v1` (gauge) | 3.56 MB | the same, plus 1.63 MB merged |
| Server RSS once the indexes are loaded | 230 MiB | 244 MiB |

Before, about 45% of verify's samples were `SegmentIndex::locate` and
the key comparisons under it, the walk over 512 `content-v1` segments.
The merged index costs about 18 bytes a key and still grows by the key
(the row), not by the segment. A follow-up would hold each key once, in
the merged entries (32 bytes of key, a slot and an ordinal), and drop the
per-segment key arrays and ordinal maps, bringing the family from about
58 bytes a key back to about 41 to 45.

## Changeset compression

ADR 0053 stores changeset rows as zstd frames compressed with a dictionary
trained on the store's own history. Measured on a local Postgres 16
(`shared_buffers` 512 MB, 4 cores shared with other work) on two
histories:

- **git/git v1.7.0**: 21,205 commits imported with `leep-git import`.
- **Linux, last 117,680 commits** (`--shallow-since=2025-06-01`, blobless
  clone): rows built by the `changeset_compression` example the way
  `leep-git` imports each commit (same fields and `extra` keys; blob hashes
  and sizes are stand-ins, which compress no better or worse than real
  ones), loaded into a Leep schema with `COPY`. These rows are larger than
  Linux's average (2,279 bytes against about 1.8 KB over all of history):
  recent commits have longer messages, more trailers and `mergetag`
  signatures.

**What a row holds**, from the example's breakdown (bytes per row): git/git
763 (parents 37, blob hashes 87, paths 50, message 374, author 35, `extra`
146); Linux 2,279 (parents 35, blob hashes 471, paths 518 for 15.1 changes,
message 856, author 38, `extra` 263). Ids and hashes, 16% and 22%, do not
compress.

**Encodings** (`cargo run --release -p leep-server --example
changeset_compression -- --hex rows.hex` or `--git DIR`), total size against
plain rows:

| Encoding | git/git | Linux |
|---|---|---|
| zstd -3 per row | 1.36x | 1.58x |
| zstd -19 per row | 1.38x | 1.62x |
| zstd -3, 32 KB segments of consecutive rows | 2.01x | 2.04x |
| zstd -19, 32 KB segments | 2.12x | 2.15x |
| zstd -3, 16 / 32 / 64 / 110 KB dictionary from the rows | 1.87 / 1.91 / 1.98 / 2.01x | |
| zstd -9, 32 / 64 / 110 KB dictionary from the rows | | 1.93 / 1.97 / 2.00x |
| zstd -1 / -9 / -19, 64 KB dictionary | 1.81 / 2.08 / 2.13x | 1.78 / 1.97 / 2.00x |
| newer half, 64 KB dictionary from the older half | 1.88x (-3) | 1.93x (-9) |
| 64 KB dictionary trained on the other history | | 1.81x |

A dictionary trained on the store's own rows gets within 2-8% of segments,
row by row, and loses 2-6% on history newer than it; one built into the
binary (trained on git/git) would be 8% worse on Linux. Training 64 KB on
50,000 Linux rows takes about 14 s.

**Codec cost** per git/git row (release build, one thread, 64 KB
dictionary): writing 6 µs at level 3 (1.98x), 22 µs at 6 (2.07x), 39 µs at
9 (2.10x, the level used); reading about 2 µs at any level, beside 3-4 µs to
decode postcard and hash the id, which every read did before.

**Tables**, before and after `leep-server compact-changesets` and `VACUUM
FULL changesets`:

| | git/git, before | after | Linux slice, before | after |
|---|---|---|---|---|
| `data`, as written | 16.19 MB (763 B a row) | 7.68 MB (362 B) | 268.2 MB (2,279 B) | 135.3 MB (1,150 B) |
| `data`, as stored (`pg_column_size`; pglz on rows over 2 KB) | 16.03 MB | 7.76 MB | 228.5 MB | 135.8 MB |
| table with TOAST and index (`pg_total_relation_size`) | 19.9 MB (938 B a row) | **10.9 MB** (512 B) | 261.8 MB (2,225 B) | **159.1 MB** (1,352 B) |
| `compact-changesets` | | 4.3 s | | 31.8 s, 275 MB peak |

The dictionary row is 64 KB. Postgres already compressed the 14% of Linux
rows over 2 KB with pglz (1.17x on all rows); zstd with the dictionary takes
what is stored from 228.5 to 135.8 MB, and rows no longer reach TOAST as
often.

**All of Linux, projected.** The table is 2.9 GB for 1,484,762 rows; the
slice's table shrank to 61% and git/git's to 55%, so about **1.6 to 1.75 GB,
saving 1.15 to 1.3 GB** (8.3 GB of Postgres before path history becomes about
7.1 GB). `compact-changesets` took about 190 µs a row on the slice with
reading and writing, so about 5 minutes, plus `VACUUM FULL`.

**Speed** on the git/git store, compressed against a copy of the same
database with plain rows (`CREATE DATABASE ... TEMPLATE`, rows reloaded), the
same release binary, alternating runs:

| | Plain | Compressed |
|---|---|---|
| Path-history derivation, `history_profile --reset`, 4 jobs (3 runs) | 22.9 / 24.1 / 21.5 s | 25.1 / 19.4 / 21.2 s |
| ... of which `get_changesets` (1,875 calls, 42,410 rows) | 1.41 / 1.66 / 1.17 s | 1.23 / 1.45 / 1.43 s |
| `log` limit 10,000, mean / best of 10 (fresh server every 5) | 0.42 / 0.39 s | 0.47 / 0.39 s |
| `log` limit 100, mean of 6 | 11 ms | 14 ms |
| `log path=Makefile` limit 50, mean / best of 6 | 53 / 31 ms | 44 / 19 ms |
| `log author=Linus` limit 100, mean / best of 6 | 178 / 139 ms | 229 / 156 ms |

Differences are within the run-to-run noise of this shared machine; the
codec adds about 2 µs a changeset read (20 ms per 10,000), and with the
tables in memory the smaller rows save no I/O. On a store larger than
memory, as all of Linux is on its VPS, half the bytes per changeset read
should make cold walks faster.

## Dropping a derived kind

`repair drop --kind history-tree-v3` (which also drops `history-node-v3`)
before and after ADR 0052. On the Linux VPS (Postgres 16, 2 vCPUs, 26.9M rows,
24 GB of values in a 33 GB `derived` table) the old dry run took 38 minutes
and the delete 6.7 to 8.5 s per 10,000-row batch with autovacuum running,
about 5.5 hours.

Reproduction: local Postgres 16, 4 vCPU Intel Xeon @ 2.10GHz, debug build of
`leep-server`, defaults except `shared_buffers`. A synthetic `derived` table
shaped like Linux's: per changeset 17 `history-node-v3` rows of 400 to 1,500
bytes (one in 40 of 6 KB, stored out of line), a `history-tree-v3` row and
four small rows of other kinds, interleaved as derivation writes them, then
three `history-node-v4` rows and a `history-tree-v4` row per changeset
appended; `VACUUM ANALYZE`d. Keys are hashes, as in Leep. "Cold" sets
`debug_io_direct = data` and `shared_buffers = 256MB`, so reads go to disk
as on a table larger than memory; direct IO also disables readahead, which
slows sequential reads (a plain sequential scan read 40 MB/s here), so cold
numbers for the walk are pessimistic. Autovacuum ran beside every delete
(it started part way through each).

| 100,000 changesets: 1.8M rows to drop, 2.6 GB table, cold | before | after |
|---|---|---|
| `--dry-run` | 153.6 s | 2.0 s |
| delete | 6,100 rows/s (killed after 710k rows) | 34,700 rows/s (51.9 s) |
| WAL per row deleted | 6.5 KB | 1.2 KB |

| 240,000 changesets: 4.3M rows to drop, 6.3 GB table | before | after |
|---|---|---|
| `--dry-run`, cold | 414 s | 7.9 s (`count(*)` in psql) |
| delete, cold | 4,900 rows/s (killed after 1.39M rows) | 37,200 rows/s (116 s; walk run as a SQL procedure) |
| delete, warm | 43,000 rows/s (100 s) | 144,000 rows/s (30 s; SQL procedure) |
| WAL | 28.5 GB (warm; 7.7 KB per row cold) | 5.1 GB |

The old delete took each batch in key order, so its 10,000 rows sat on about
10,000 pages scattered over the table: read at random, and each changed page
logged in full again after every checkpoint (6.5 to 7.7 KB of WAL per 1 KB
row; 28.5 GB to delete 4.3M rows from a 4.9 GB heap). The walk reads each
page once in order and logs it about once: the WAL is about the heap's size.
With a stale estimate the walk statement, left to the planner, became an
index scan over the whole kind for every page range; it runs with index paths
off (a test checks the plan).

Extrapolated to Linux (26.9M rows, 6.2 times the larger reproduction): the
old dry run predicts 43 minutes (38 measured on the VPS), the new one about a
minute. The new delete reads 33 GB in order and writes about 33 GB of WAL and
33 GB of pages: 10 to 20 minutes at 150 to 300 MB/s, against 5.5 hours. The
cold reproduction's 5.7 times speedup, with its handicapped sequential reads,
bounds it at about an hour. A kill part way and a rerun finished the drop and
left every other kind's row count as it was.

SQLite (release build, warm, 24,000 changesets: 432,000 rows to drop from a
520 MB file): dry-run count 4.6 s to 61 ms; delete 20,900 to 40,800 rows a
second (rowid walk, 40 steps).

## One million changesets of history

Every swarm above runs on a history a few tens of thousands of changesets
deep, because that is as far as a swarm gets in an hour. This section puts
the same workload on top of 1,000,000 changesets of linear history, to see
what depth alone costs.

**Setup.** The 4-vCPU, 8 GB cloud box of "Many agents landing on one
branch" (Ubuntu 24.04, Postgres 16 in Docker with `shared_buffers=1GB`,
filesystem blobs on the same 20 GB disk), main at #249 built in release.
`leep-history-gen` (now `cargo run --release -p leep-server --example
history_gen`) wrote the history straight through
`Repo`, without HTTP, in ten resumable steps of 100,000
(`--until 100000`, `200000`, ...), with an incremental `leep-server repack`
(`--fence 60s`, nothing else running) after each step, since its uploads stay
loose until a repack and land batches would have been packed. The tree is
monorepo-shaped: 20,000 files of 40 lines in 256 leaf directories
(`src/mNN/sNN/`), the swarm's 200 seeded files `d*/f*` and its 8 hot files
`hot/h*` (200 lines). Each changeset edits 1 file (50%), 2 (35%) or 3
(15%), one line each; 5% of edits go to a hot file, 0.2% to a seeded file,
0.5% create a file, and a fifth of the rest go to 1% of the `src` files. The
ref moves every 2,000 changesets with a ref log entry per changeset, as lands
write them. At the head: 28,437 files.

**Writing it.** 3,820 s for 1,000,000 changesets (262 a second); the rate
fell from about 430/s over the first 20,000 to 190-250/s after 800,000. The
ten repacks took 115-223 s each (26 minutes in all). Both stores grow
linearly, about 2.4 KB of Postgres and 1.5 KB of packed blobs per changeset:

| Generation | Postgres (`pg_database_size`) | Blobs (packed) | Step: write / repack |
|---|---|---|---|
| 100,000 | 243 MB | 140 MB | 256 s / 115 s |
| 300,000 | 720 MB | 432 MB | 351 s / 131 s |
| 500,000 | 1.20 GB | 738 MB | 370 s / 141 s |
| 700,000 | 1.70 GB | 1.05 GB | 379 s / 142 s |
| 1,000,000 | 2.43 GB | 1.52 GB | 409 s / 159 s |
| 1,000,000, indexes warm | 4.19 GB | 1.52 GB | |

At 1,000,000, before any index: `derived` 1.76 GB (the skiplists alone 790
bytes a changeset, 790 MB), `changesets` 394 MB, `ref_log` 270 MB. The blobs
are two packs (1.21 GB with a 306 MB index; 1.36M objects, 996k of them
deltas). Warming added the history index (1.19 GB of rows) and the log
filter (172 MB).

**Warming the indexes.** `leep-server --indexing lease` on the new store,
page cache dropped. Derivation is not lazy: the index lease holder starts
from the head and derives the whole missing history at once.

| Index | Caught up to the head | Rate |
|---|---|---|
| search (`tree-trigrams-v1`, head only) | under 20 s | |
| log filter (`log-filter-v1`) | 70-78 s | about 14,000 changesets/s |
| history (`history-tree-v4`) | 542 s | about 1,850 changesets/s |

Server RSS was 1.0-1.3 GB throughout the warm-up, and 1.72-1.83 GB (high water
mark) after each swarm run below.

**Single operations**, over HTTP on loopback, on a new server process with
the page cache dropped (Postgres was not restarted, so its buffers stay
warm). "Cold, first" is the first such start after the warm-up, when
Postgres's buffers held index rows; "cold, again" a second start; "repeat"
the same request a second and third time.

| Operation | Cold, first | Cold, again | Repeat |
|---|---|---|---|
| `log` 100 | 327 ms | 34 ms | 4-9 ms |
| `log` 10,000 | 6.9 s | 0.34 s | 0.13-0.18 s |
| `diff` head~1 to head | 10 ms | 3.5 ms | 1 ms |
| Full file listing (28,437 files) | 352 ms | 55 ms | 16-30 ms |
| `last-change d3/f7` (13 changes, last at 944,066) | 6 ms | 1.9 ms | 1 ms |
| `last-change` of a `src` file | 3.9 ms | 1.7 ms | 0.8 ms |
| `log path=d3/f7` (all 13, back to generation 1) | 139 ms | 18 ms | 11 ms |
| `blame d3/f7` (5 lines) | | 343 ms | 2.5 ms |
| `blame` of a `src` file (41 lines) | | 2.0 s | 8 ms |
| `blame hot/h0` (about 10,000 changers; 397 lines) | 408 at 25 s | 61 s | 10 ms |
| `blame hot/h1`, after `hot/h0` | | 43 s | |

The hot-file blame ran on a server with `--request-timeout 900s`. Under the
default 25 s it answered 408 three times in a row, 75 s in all against the
61 s it needs, so a blame cut off by the timeout evidently keeps no
progress and never finishes. Once one has
finished its answer is cached and the next blame at a later head is quick.

**The swarm on top**, 1,000 agents, the flags of `box_bench.sh` (server on
CPUs 0-1, swarm on 2-3, `--indexing lease --request-timeout 25s`,
`--think-ms 2000 --reads 4 --stale 4 --files 2 --ramp 60 --duration 300
--indexing-header stale-ok`). "Shallow" is the swarm's own small tree from an
empty store: the earlier run on main, and a run of this build. "Wide" is the
deep store's tree after only 1,000 generations (`leep-history-gen --until
1000`), which separates the cost of the tree from that of the depth. The two
deep runs were back to back on one server; `hot/h0` and `hot/h1` had cached
blames from the table above, the other six hot files did not.

| | Shallow (earlier) | Shallow (this build) | Wide, 1,000 deep | 1M deep, run 1 | 1M deep, run 2 |
|---|---|---|---|---|---|
| lands/s | 81.2 | 82.0 | 80.9 | 76.4 | 77.8 |
| land p50 / p99 | — / 134 ms | 15 / 64 ms | 29 / 207 ms | 106 / 4,368 ms | 99 / 4,539 ms |
| land batch mean | | 1.4 | 2.0 | 5.4 | 4.2 |
| create p99 | | 26 ms | 45 ms | 122 ms | 238 ms |
| blame p50 / p99 | 5.9 / 72 ms | 3.3 / 44 ms | 19 / 91 ms | 27 / 186 ms | 25 / 179 ms |
| blame shed | | 289 | 1,240 | 3,366 | 2,487 |
| log p99 | 54 ms | 36 ms | 64 ms | 81 ms | 90 ms |
| search p99 | | 43 ms | 68 ms | 79 ms | 69 ms |
| index lag, history p50 / max | 13 / 39 | 11 / 30 | 13 / 44 | 13 / 81 | 10 / 98 |
| errors | | none | none | 6 blame 408 | none (82 lands not admitted) |

Lands only (`leep-land-bench --files 2`, no reads, 60 s per step), the deep
store against the wide one:

| Agents | Wide, 1,000 deep: lands/s, p50 / p99 | 1M deep: lands/s, p50 / p99 |
|---|---|---|
| 16 | 484, 16 / 31 ms | 167, 51 / 235 ms |
| 64 | 454, 71 / 154 ms | 191, 223 / 691 ms |

The server's replay histogram puts the difference in the replay: 0.74 ms a
land on the wide store against 2.75 ms on the deep one.

**What this shows.**

- Size grows linearly with depth (2.4 KB of Postgres, 1.5 KB of packed
  blobs per changeset before indexes, 4.2 KB of Postgres after) and nothing
  fell over: every write, repack and index pass finished, with RSS flat.
- Reads that go through an index hardly notice the depth. `last-change`,
  `log` with a path, `diff`, the listing and `log` 100 answer in
  milliseconds at a million changesets, as at a thousand; the log of a file
  changed 13 times reaches generation 1 in 11 ms.
- An empty server takes 9 minutes to index a million changesets of history,
  mostly the history index (1,850 a second on two cores).
- The swarm still lands within 5-7% of its offered rate (76-78 lands/s
  against 81-82), but the land tail grows twentyfold (p99 4.4-4.5 s against
  207 ms on the same tree at depth 1,000). The land-only bench shows why: at
  depth a land's replay costs 3.7 times as much and the land path's ceiling
  falls from about 470 to about 180 lands a second, close enough to the
  offered rate that queues form. The cause was the skiplist: each copy
  read log2(depth) skiplist rows one after another (see "Skiplists off the
  land path" below).
- Blame on a hot file is the one operation that does not scale: about 10,000
  changers spread over a million generations take 43-61 s on this box, more
  than the 25 s request timeout, and a timed-out blame keeps no progress.
- Some of the swarm's cost is the tree, not the depth: going from the
  swarm's 208 files to about 20,400 at depth 1,000 already moves land p99 from
  64 to 207 ms and blame p50 from 3.3 to 19 ms.

**What it doesn't show.**

- The history is linear and synthetic: one writer, no merges, small edits,
  file sizes and change shapes from a generator rather than a real
  repository. Real histories have merges, renames and large changes.
- One box, one run per configuration (two for the deep swarm), Postgres and
  the swarm sharing two vCPUs. Differences of 10-20% in tails are noise;
  the twentyfold land tail and the hot-file blame are not.
- Cold means a new server process and an empty page cache, never a
  restarted Postgres; first touches against an empty buffer pool would be
  slower than the "cold" columns.
- The writer bypasses the land path, so the generation rate is not a land
  rate, and it writes the history before any index exists, so it does not
  measure the warmer keeping up with a history growing at this depth.

### Skiplists off the land path

ADR 0079. The replay difference above was the copies' skiplists: building
one reads the lists of the first-parent ancestors 1, 2, 4, ... steps up,
one after another, and on a deep history the high ones are rows no cache
holds, a different set for every copy. A land batch now reads them a level
at a time for all its copies, on a task beside its replays.

**Setup.** This repository's 4-vCPU dev box (Postgres 16 on the same box,
`shared_buffers=1GB`), release builds of main at #251 and of this change.
Two stores from `leep-history-gen`, each repacked: 150,000 generations
("deep") and 1,000 ("wide", the same tree). Each run starts from a copy of
the store (`createdb --template`, the blob directory copied) and a new
server pinned to CPUs 0-1 (`--warm-interval 0 --request-timeout 0`), with
`leep-land-bench --files 2 --agents 16,64 --duration 30` on CPUs 2-3. Two
runs of each; replay is `leep_land_replay_seconds` over both agent counts.

| | Deep, before | Deep, after | Wide, before | Wide, after |
|---|---|---|---|---|
| lands/s, 16 agents | 142.8, 185.5 | 249.1, 249.4 | 256.2, 267.4 | 240.1, 282.9 |
| lands/s, 64 agents | 214.7, 203.7 | 296.9, 327.3 | 329.6, 299.0 | 294.8, 324.9 |
| land p99, 16 agents | 370, 93 ms | 60, 57 ms | 52, 55 ms | 66, 48 ms |
| land p99, 64 agents | 239, 312 ms | 113, 135 ms | 107, 104 ms | 90, 102 ms |
| replay per land | 2.79, 2.81 ms | 0.56, 0.53 ms | 0.45, 0.48 ms | 0.40, 0.39 ms |
| skiplist derivation, mean | 1.33 ms | 0.11 ms | 0.06 ms | 0.02 ms |

**What this shows.** At 150,000 deep the skiplist was nearly all of the
replay's extra cost (1.33 of about 2.3 ms); with the rows read ahead the
deep store lands as fast as the wide one, and the depth no longer shows in
the replay. The wide store's differences are run-to-run noise.

**What it doesn't show.** 150,000 deep, not 1,000,000: the old cost grew
with log2(depth) minus what the cache holds, so the gain at a million is
expected to be larger, but it was not rerun. One box, two runs per cell;
Postgres shares the box. These numbers are of the first version, which also
ran a create's skiplist beside its tree write and started the plan before
the batch's other reads. In the 1,000-agent mixed swarm, 500,000 deep, that
version regressed badly (ADR 0079, section 3); both were changed, and the
swarm is to be rerun.

## Checkout from a remote sandbox

How long `leep init` takes from an agent sandbox far from the server, and
how much `LEEP_DOWNLOAD_JOBS` (parallel blob downloads, see
[CLI.md](CLI.md)) buys. Measured 2026-12-12 from a 4 vCPU cloud sandbox
through its HTTPS egress proxy to a shared Leep server that 11 other agents
were using at the same time.

**Method.** The repository at `review/cli-parallel-blob-downloads`
(`f19340afbaa2`): 869 files, 13.7 MB. Each run is
`LEEP_CACHE_DIR=<new empty dir> LEEP_DOWNLOAD_JOBS=<n> leep init --ref <ref> <new empty dir>`,
timed by wall clock around the process, after which both directories are
deleted, so every run downloads every blob. The six settings ran
round-robin (1, 4, 8, 16, 32, 64, then again) three times, so drift in
server load hits each setting alike; the table gives the median and the
spread of the three. `128` ran afterwards as an extra point. A warm run
(the default cache already holding every blob) gives the floor that
parallelism cannot remove: the tree, the files written, process start
and the TLS handshake.

| `LEEP_DOWNLOAD_JOBS` | Median | Runs | Speedup vs. 1 | Files/s | Latency per blob GET |
|---|---|---|---|---|---|
| 1 | 244.6 s | 239.9 - 246.4 s | 1.0x | 3.6 | 0.28 s |
| 4 | 65.4 s | 63.1 - 66.0 s | 3.7x | 13.3 | 0.29 s |
| 8 | 33.9 s | 32.5 - 34.9 s | 7.2x | 25.6 | 0.30 s |
| 16 (old default) | 18.2 s | 17.6 - 18.5 s | 13.4x | 47.7 | 0.31 s |
| 32 (new default) | 9.8 s | 9.7 - 10.0 s | 25.0x | 88.9 | 0.30 s |
| 64 | 6.1 s | 5.9 - 6.3 s | 39.9x | 141.8 | 0.34 s |
| 128 | 4.0 s | 4.0 - 4.6 s | 60.5x | 215.1 | 0.36 s |
| warm cache (no download) | 1.6 s | 1.5 - 1.6 s | | | |

"Latency per blob GET" is `jobs x (median - 1.6 s) / 869`: how long each
download took while that many were in flight. Other points:

- **Sparse.** `leep init --prefix crates/leep-cli` (16 jobs, the default
  then) wrote 69 files, 1.0 MB, in 2.8 s.
- **Round trip.** `leep refs` takes 0.55 - 0.59 s (median 0.56 s, three
  runs), a new process with a new TLS connection and one request. A blob
  GET on a kept-alive connection is the 0.28 s above.

**Reading it.** Each blob is one request, and a checkout is bound by round
trips, not bandwidth: 13.7 MB in 244 s is 56 KB/s. The time halves with
each doubling of the jobs up to 32, and the latency per request stays at
0.28 - 0.31 s, so nothing on the path queues yet. From 64 the latency per
request rises (0.34 s, then 0.36 s): the proxy or the server starts to
queue, and each doubling buys less (1.6x, then 1.5x). On a link with a
round trip of a millisecond the setting hardly matters; the warm floor
dominates.

**Default.** 32. It halves a cold checkout over a slow link against 16,
and it is still in the range where requests do not queue. Higher is faster
here, but a server may cap the requests one token has in flight
(`--max-concurrent-per-token`, a token's `concurrency`; the example in
[DEPLOY.md](DEPLOY.md#request-limits) is 8 server-wide and 32 for one
token, and
[OPERATIONS.md](OPERATIONS.md#request-limits) suggests about the cores you
give one token). A client over the cap gets `429`s, which it retries a few
times and then fails the checkout, so the default stays at or under common
caps. An agent far from a server with no cap can set
`LEEP_DOWNLOAD_JOBS=64` or more; an operator who caps tokens below 32
should tell agents to lower it.

**Ideas (not implemented).** The latency, not the bytes, is the cost: a
batched blob download (many hashes per request, the way
`POST /v1/blobs/missing` already asks about many at once) would make a
cold checkout a handful of round trips at any job count.

## Commit uploads and a per-token cap

A commit uploads each new file as one `PUT /v1/blobs/{hash}`,
`LEEP_UPLOAD_JOBS` at a time. Like a checkout, it waits on round trips.
Measured 2026-12-22 on one 8-vCPU sandbox: a release `leep-server` with
SQLite and file blobs, reached through a local proxy that delays each
chunk by 25 ms each way, and a commit of 500 new files of about 2.7 KB
each (cold cache, three runs each):

| Server cap (`--max-concurrent-per-token`) | 8 jobs | 32 jobs |
|---|---|---|
| none | 3.8 - 4.0 s | 1.17 - 1.19 s |
| 16 | 3.8 s | 2.0 - 2.1 s |
| 8 | 3.85 s | 2.5 - 3.85 s |
| 4 | 7.4 - 7.6 s | 6.4 - 7.4 s |

**Default.** 32, as for downloads: 3.3x faster than 8 without a cap. The
server does not tell a client its cap, so the client finds it: a `429`
halves how many uploads go at once, and the refused blob is sent again
after the stated pause (up to 8 tries; a pause over 10 s is reported
instead). Only a refusal of an upload sent at the current width narrows
it, since a burst of refusals all say the same thing. Under a cap, 32
jobs cost 16 - 40 refusals per commit and are never slower than 8. A
first version narrowed to what was in flight when the refused upload
went; the server sees a burst in another order than the client sent it,
so it fell to one upload at a time (27 s under a cap of 8). Before this,
a refused upload failed the commit, so 8 jobs against a cap of 4 (or a
cap of 8 with other requests in flight) could fail it.

## Full checkout at 100,000 files

How a full checkout, and the commands an agent runs in it, behave at
100,000 files. Measured 2026-12-23 on one 8-vCPU, 8 GB sandbox (ext4).
The server is a release `leep-server` whose metadata store is SQLite (not
Postgres) and whose blobs are files. Client and server share that one
machine: the CLI reaches the server on localhost, either directly or
through `leep-scale proxy`, which delays every chunk by 25 ms each way (a
50 ms round trip, bandwidth not limited). `scripts/scale-checkout.sh` runs everything below; the raw
measurements are in
[research/scale/checkout-100k-2026-12-23.jsonl](research/scale/checkout-100k-2026-12-23.jsonl).

**The tree** (`leep-scale tree --files 100000 --seed 1`,
[research/scale/tree-100k.json](research/scale/tree-100k.json)): 100,000
files, 755 MB, in 7,479 folders, 13 files to a folder on average. Most
files are 3 to 6 folders deep (1% at the root, a tail to 12 deep). Text
files have log-normal sizes (median 2.5 KB; the largest 1 MB); 1% are
empty; 482 binary files (20 KB to 1 MB, incompressible) hold 251 MB. It
was imported as one commit and land on `main`.

**Method.** Each line was run three times, the median is given and the
range follows. Peak memory is the CLI's from `wait4`, in the median run.
The server's is its high-water mark over the run, reset before it
(`/proc/PID/clear_refs`), in the median localhost run, with that run's
resident memory just before it in brackets. Requests are
the server's own `leep_http_requests_total` over the run. Cold means an
empty `LEEP_CACHE_DIR`; warm means a new folder with the cache of the
cold run. Every run starts once the server has been idle (background
indexing of the import took about four minutes of one core).

| Operation | Localhost | 50 ms RTT | Requests | CLI peak | Server peak |
|---|---|---|---|---|---|
| `leep init`, cold | 10.0 s (9.9 - 10.1) | 12.1 s (12.0 - 12.4) | 144 | 167 MB | 709 MB (from 506) |
| `leep init`, warm | 7.5 s (7.4 - 13.9) | 8.1 s (7.9 - 8.8) | 11 | 90 MB | 473 MB (from 422) |
| `leep status`, clean | 0.53 s | 0.64 s | 2 - 3 | 67 MB | unchanged |
| `leep switch -c NAME` | 0.64 s | 0.72 s | 1 | 83 MB | unchanged |
| `leep switch` to a branch 5 files away (each way) | 1.4 s | 2.2 - 2.3 s | 12 - 16 (medians 12 and 14) | 103 MB | unchanged |
| `leep commit`, one changed file | 0.61 s | 0.73 s | 2 - 3 | 98 MB | unchanged |
| `leep land`, that commit | 0.75 s | 0.92 s | 2 - 3 | 97 MB | unchanged |
| first `leep commit` of the whole tree (once) | 62.5 s | 196 s | 98,980 / 99,041 | 128 / 180 MB | 607 / 996 MB |
| `git clone` of the same tree (one commit, repacked; `git daemon`) | 15.1 s | 15.3 s | | 462 MB | |

The 13.9 s warm run was the first, while the server was still indexing;
the idle wait now needs 15 quiet seconds. A cold init is 132
`POST /v1/blobs/batch` requests, 10 pages of `GET /v1/files` (15 MB
of listing) and two small ones; the CLI spends 12.9 s of CPU in it, on
several threads. A warm init is single-threaded and bound by the file
system: `perf` puts most of its time in the kernel creating files
(ext4 metadata checksums, path walks), 8% in hashing.

**Server memory.** The 420 - 530 MB the server keeps after the import
is its blob cache, which is bounded, plus a base that does not grow.
`scripts/scale-server-memory.sh` imports the tree, waits four minutes
and runs eight cold inits, sampling every 5 s
([research/scale/memory-default.tsv](research/scale/memory-default.tsv),
[research/scale/memory-cache-bytes-0.tsv](research/scale/memory-cache-bytes-0.tsv)):

| | Idle after the import: first two minutes, then settled | During cold inits | Idle at the end |
|---|---|---|---|
| Defaults | 436 - 775 MB, then 494 - 495 MB | 434 - 745 MB | 436 - 508 MB |
| `--cache-bytes 0` (no blob cache) | 165 - 481 MB, then 189 - 190 MB | 188 - 404 MB | 190 - 243 MB |

The first two minutes after the import are the server indexing it.

With the defaults, the blob cache (`leep_blob_cache_bytes`) fills to its
256 MiB cap (`--cache-bytes`) during the import and stays there; the
derived-data caches hold 38 MB of their 468 MiB (`--derive-cache-bytes`).
Neither run grew over the eight inits.

**Disk.** The checkout is 992 MB and the object cache 958 MB (blobs are
kept as they are, not compressed), 1.95 GB for each agent with its own
cache. The server's store was 0.83 GB after shutdown (586 MB of
compressed blobs, 234 MB of SQLite); it measured 1.67 - 1.78 GB while
running. The git clone is 1.43 GB, of which the pack is 451 MB. The git
comparison is against a repository of one commit: a real clone also
carries all of history, which this one does not. Its numbers take three round trips, so
latency hardly shows, and are bound by `index-pack` (15 s of CPU).

**Killed part way.** A cold init was killed (SIGKILL) at a quarter and at
three quarters of its median time, then finished:

| Killed | State left | Finished with | Time | Downloaded again |
|---|---|---|---|---|
| while downloading (2.5 s local, 3.0 s at 50 ms) | no files, cache 292 - 671 MB; `status` says "no base yet", clean; `leep init` again refuses ("already a leep working copy") | `leep sync` | 8.7 s / 11.3 s | at 50 ms: the killed run received 244 MB and the retry 547 MB, 791 MB in all against 774 MB for one cold init; of the 17 MB extra, 15 MB is the listing asked again, so about 2 MB of blobs came twice |
| while writing files (7.5 s / 9.1 s) | 49,000 - 65,000 files; `status` says the checkout was interrupted and to run `leep checkout ID` | `leep checkout ID` | 13.6 s / 12.3 s | at 50 ms the retry received 15 MB: the listing |

Both retries reuse the cache, so almost nothing is downloaded twice. The
second kind rewrites all 100,000 files, not just the missing ones. After
it, `leep status` shows one file as added: `.NAME.leep-tmp-PID`, the
temporary file the killed process was writing when it died
(`materialize::write_file`), so the next commit would record it. This
happened in all three runs that killed during writing;
`scripts/scale-killed-checkout.sh` reproduces it on a 20,000-file tree
(exit 1 while it happens; a kill lands inside a write in about one try
in three).

**Reading it.** At this size a full checkout costs seconds, not minutes,
and latency adds about 2 s to a cold one (12 s against 10 s); requests
stay at 144 for 100,000 files because downloads are batched (ADR 0111).
Everyday commands in the checkout stay under a second, dominated by
reading the 100,000 files' metadata (0.5 s). Two things scale with the
size of the repository rather than with the change:

- The first commit of a tree uploaded each file as its own `PUT`: 99,000
  requests, 62 s on localhost and 196 s at 50 ms (32 at a time). Batched
  uploads (ADR 0134) take it to 113 requests and about 25 s on both;
  see "Batched upload".
- Moving the working copy between two commits lists the whole target
  (10 pages, 15 MB) even when 5 files differ: 1.4 s on localhost, 2.3 s at
  50 ms, more on a link with little bandwidth. A warm init and both
  retries pay the same 15 MB. Since ADR 0137 a move goes by a proven diff instead; see "Moves by
  diff" below. A warm init and the retries still list.

### Moves by diff

[ADR 0137](adr/0137-moves-list-by-a-proven-diff.md) builds the target's
files from the working copy's record and one `GET /v1/diff`, proven
against the target's root tree, instead of listing them. Measured
2026-12-23 on the same machine and setup as above (release build, SQLite,
localhost and 25 ms each way), on a tree of the same shape (100,000
paths, 7,479 folders) whose files are small (median 200 B): the listing's
cost follows the paths, not the bytes. Each step ran with
`LEEP_LIST_BY_DIFF=0` and without it, interleaved, on the same binary and
data; medians of 3 runs (6 for the switch), localhost / 50 ms.
`scripts/scale-switch-by-diff.sh` runs it. Raw:
[research/scale/switch-by-diff-2026-12-23.jsonl](research/scale/switch-by-diff-2026-12-23.jsonl).

| | Listing | By diff | Requests | Listing pages | Server CPU (local) |
|---|---|---|---|---|---|
| Switch to a branch 5 files away | 1.56 s / 2.38 s | 0.98 s / 1.34 s | 15 → 6 | 11 → 0 | 0.58 → 0.07 s |
| Land on a moved branch, clean | 1.54 s / 2.32 s | 0.94 s / 1.28 s | 15 → 6 | 11 → 0 | 0.66 → 0.10 s |
| Land on a moved branch, one uncommitted change carried | 2.67 s / 4.35 s | 1.54 s / 2.24 s | 32 → 13 | 22 → 0 | 1.23 → 0.13 s |
| Sync onto a moved branch with one uncommitted change | 2.53 s / 4.06 s | 1.35 s / 1.97 s | 29 → 10 | 22 → 0 | 1.13 → 0.10 s |

(11 pages, not 10: this tree holds one more file than 100,000.) A move by
diff asks for one diff and one log entry for each listing it replaces
(the carry and the sync replace two: the new base and the rebased
snapshot). The client's CPU hardly changes (0.99 → 0.91 s for the
switch): what is left is reading the files' metadata, `state.json` and
the 60-80 ms of hashing the map, so that is now the floor rather than the
listing. A sparse checkout still lists.

## Batched upload

What `POST /v1/blobs/upload` (ADR 0134) does to a commit of many new
files. Measured 2026-12-23 on the sandbox and with the settings of "Full
checkout at 100,000 files": 8 vCPUs, 8 GB, release builds, a
`leep-server` with SQLite metadata and file blobs on the same machine,
reached directly or through `leep-scale proxy` adding 25 ms each way. The
tree is the same `leep-scale tree --files 100000 --seed 1` (755 MB). Each
line is the import step of `scripts/scale-checkout.sh`: a fresh server,
then one `leep commit` of the whole tree, measured by `leep-scale measure`
(requests are the server's `leep_http_requests_total`). One run per line.

| First commit of the tree | Localhost | 50 ms RTT | Requests | Server peak |
|---|---|---|---|---|
| One `PUT` per blob (before) | 62.5 s | 196 s | 98,980 / 99,041 | 607 / 996 MB |
| Batches | 25.1 s | 25.6 s | 113 | 757 / 673 MB |

The 113 requests are 101 batches, 10 `POST /v1/blobs/missing`, the
create and a notices poll. Latency no longer shows: four batches of up to
8 MiB in flight hide the round trip, and both runs are bound by CPU,
about 23 to 25 s of the server's and 17 s of the CLI's, including a
`POST /v1/changesets` of 9 to 10 s that creates the 100,000-file
changeset. The CLI's peak is 246 / 253 MB (128 / 180 MB before), for the
batches it encodes. The 50 ms baseline is not like for like on memory:
its server had served before and started from 391 MB resident, against
about 23 MB for every other line, so its 996 MB peak includes that.
Without the cache copy below, the same commit took 25.0 s and 23.5 s, so
the copy costs less than the 1 to 2 s the runs vary by.

A commit of 2,000 new files of about 2.5 KB on localhost, three runs each,
median and range:

| Build | Time | Requests | Server peak |
|---|---|---|---|
| Before (single `PUT`s) | 1.49 s (1.48 - 1.51) | 2,003 | 47 MB |
| Batches | 0.36 s (0.36 - 0.37) | 5 (2 batches) | 41 MB |
| Batches, `LEEP_BLOB_UPLOAD_BATCH=0` | 1.43 s (1.37 - 1.48) | 2,003 | 48 MB |

A one-file commit is one `PUT` in all three.

**Server memory.** The blobs of a batch reach the store as slices of the
request body, and the blob cache, charged per entry by its length, used
to keep them as they were: each cached 2.5 KB blob kept its whole 8 MiB
body alive, so `--cache-bytes` (256 MiB) did not bound what it held. On
the 100,000-file commit the server's resident memory climbed through the
6.5 s of batches to 831 MB, with at most four batches in flight, and fell
in the create, whose tree nodes evicted those slices. The cache now
stores copies (ADR 0134, section 5). Where the memory goes, split at the
request times in the server's log
([research/scale/upload/memory.sh](research/scale/upload/memory.sh); one
run per line, localhost):

| Server | End of the batches | Peak in the batches | Peak in the create | High-water mark |
|---|---|---|---|---|
| Slices cached (before the copy) | 831 MB | 831 MB | 831 MB | 834 MB |
| Slices cached, `--cache-bytes 0` | 236 MB | 236 MB | 566 MB | 566 MB |
| Slices cached, `--cache-bytes 0 --background-repack off` | 79 MB | 125 MB | 213 MB | 213 MB |
| Copies cached | 508 / 724 / 669 MB | 508 / 749 / 712 MB | 717 / 729 / 684 MB | 725 / 749 / 712 MB |
| Copies cached, `MALLOC_MMAP_THRESHOLD_=131072` | 511 MB | 581 MB | 573 MB | 597 MB |

- About 600 MB of the 831 MB was request bodies kept by the cache. With
  copies, the end of the batches should be the 236 MB without a cache
  plus the cache's 256 MiB (268 MB), 504 MB; with a fixed `malloc`
  threshold it measured 511 MB.
- With glibc's defaults the same run ends the batches anywhere from
  508 to 724 MB. That is freed memory `malloc` has not given back, not
  memory anything holds: once an 8 MiB body is freed, glibc raises its
  `mmap` threshold, later bodies come from the heap, and the small cached
  copies placed after them keep that memory from going back to the
  system. Pinning the threshold keeps the bodies in mappings of their
  own, returned on free, and the run lands on 511 MB.
  `--malloc-trim-bytes` paces the trims that give such memory back
  ("Memory per process" in `docs/OPERATIONS.md`).
- About 110 MB is the background repack merging the packs the batches
  write (each batch is written as one pack, ADR 0068; more than 32 start
  a merge). That is expected, and passes when the merge does.
- The rest, about 90 MB above a 36 MB base, is four bodies in flight and
  their decoded copies.

**Slow uplinks.** Four full batches in flight need about 115 KiB/s
between them to finish inside their timeouts (30 s plus the body at
32 KiB/s). Below that a batch times out and the upload steps down: one
batch at a time, then batches of at most 1 MiB, then a `PUT` per blob,
which finishes wherever single uploads of small files did. Each step
costs the timeout of the batch that failed, up to 286 s at the first.
This was not measured on a real slow link. The CLI's tests drive it
against a mock that takes bodies at a fixed rate shared by every batch
in flight, with the timeouts scaled down.

## Agents on separate branches

Many agents, each with its own folder, object cache, session and branch,
each editing, committing and landing on its branch in a loop; then the
same number all landing on one branch. Measured 2026-12-23 on the same
8-vCPU, 8 GB sandbox as "Full checkout at 100,000 files". Client and
server share that machine, so agents, server and database compete for the
same 8 cores. `scripts/scale-branches.sh` runs it
(`leep-scale branches`); raw reports are in
[research/scale/branches/](research/scale/branches/).

**Method.** A scratch release `leep-server` (file blobs; metadata in
SQLite, then again in Postgres 16 on the same machine) holds a 1,001-file
tree (6 MB) on `main`. Each agent is real `leep` processes:
- `leep init` with its own `LEEP_CACHE_DIR`;
- `leep switch -c scale/RUN/aI` and a first land creating the branch, then
  `leep session start` (`LEEP_AGENT_SESSION` is its own);
- for 60 s, with no pause: append a line to its own file, `leep commit`,
  `leep land`.

In the shared runs every agent lands on `scale/RUN/shared`, still each on
its own file. Latency is per command, process start included. Server CPU
comes from `/proc` every second; the machine's busy share comes from
`/proc/stat` (iowait counted as idle); client CPU is all the `leep`
processes' together. The server's peak memory is its high-water mark,
reset at the start of each run; since resident memory does not shrink,
it includes what the server already held from the runs before. The
store each report is of is recorded in it from now on (`store`, with
Postgres's version); the committed reports predate that: the Postgres
runs used PostgreSQL 16.16 (`SHOW server_version`: `16.16 (Debian
16.16-1.pgdg12+1)`) on this machine.

| Store | Agents | Branches | Lands/s | Land p50 / p95 | Commit p50 / p95 | Errors | Server CPU (cores) | Server peak | Machine busy | Clients' CPU (cores) |
|---|---|---|---|---|---|---|---|---|---|---|
| SQLite | 8 | own | 78.7 | 40 / 75 ms | 50 / 111 ms | 0 | 2.3 | 249 MB | 59% | 2.0 |
| SQLite | 8 | one | 76.0 | 60 / 88 ms | 37 / 81 ms | 0 | 2.4 | 383 MB | 67% | 2.5 |
| SQLite | 32 | own | 68.3 | 211 / 309 ms | 249 / 372 ms | 0 | 2.5 | 422 MB | 58% | 1.8 |
| SQLite | 32 | one | 54.3 | 362 / 515 ms | 216 / 346 ms | 0 | 2.5 | 609 MB | 63% | 2.0 |
| SQLite | 128 | own | 58.9 | 0.94 / 1.83 s | 0.97 / 2.18 s | 0 | 2.5 | 659 MB | 56% | 1.5 |
| SQLite | 128 | one | 46.0 | 1.96 / 2.67 s | 0.79 / 1.39 s | 0 | 2.1 | 863 MB | 69% | 2.6 |
| Postgres | 32 | own | 117.3 | 130 / 197 ms | 132 / 222 ms | 0 | 2.1 | 336 MB | 82% | 3.0 |
| Postgres | 32 | one | 87.3 | 222 / 309 ms | 139 / 230 ms | 0 | 2.0 | 507 MB | 82% | 3.2 |
| Postgres | 128 | own | 96.5 | 0.63 / 1.04 s | 0.61 / 1.05 s | 0 | 2.3 | 752 MB | 80% | 2.6 |
| Postgres | 128 | one | 59.1 | 1.34 / 1.81 s | 0.80 / 1.38 s | 0 | 1.6 | 841 MB | 80% | 3.2 |

No command failed in any run, and no land needed a second attempt (on one
branch the server replays a land onto the moved head itself). Setting up
128 agents (init, branch, first land, session) took 10.2 - 12.2 s. A
first SQLite run of the separate-branch rows gave 77.5, 65.8 and 56.2
lands per second.

**Correctness.** After each run every agent's last land is retried until
it succeeds (none was needed), then:
- *own branches*: each branch, from the base to its head, holds exactly
  `scale aI start` and `scale aI #1 ... #N`, its agent's commits in order;
  its diff from the base is only that agent's file; and the file on the
  branch is byte for byte what the agent wrote. The 25,458 lands of the
  five separate-branch runs whose reports are committed passed. A first
  SQLite run of the same three rows also passed, with 12,111 more lands;
  its three reports were deleted by mistake before they were copied, so
  its figures come from its log;
- *one branch*: every agent's commits are on it exactly once, nothing else
  is, and every agent's file is exactly as written (19,594 lands).

Nothing was lost, duplicated or crossed over.

**Landing the branches.** After each separate-branch run, every branch is
squash-landed (`leep land --squash --ref scale/RUN/main`), all agents at
once, onto a fresh copy of `main`:
- 4 of the branches also add `scale/RUN/overlap.txt` with a different
  line each: a real conflict;
- 8 others each rewrite their own line of `scale/near.txt`, a file on
  `main`, two untouched lines apart.

| Store | Agents | Landed | Refused (exit 5) | Wall time | Overlapping: landed / refused | Same file, own lines: landed |
|---|---|---|---|---|---|---|
| SQLite | 8 | 5 | 3 | 0.77 s | 1 / 3 | 4 of 4 |
| SQLite | 32 | 29 | 3 | 1.22 s | 1 / 3 | 8 of 8 |
| SQLite | 128 | 125 | 3 | 3.15 s | 1 / 3 | 8 of 8 |
| Postgres | 32 | 29 | 3 | 0.95 s | 1 / 3 | 8 of 8 |
| Postgres | 128 | 125 | 3 | 2.81 s | 1 / 3 | 8 of 8 |

In every run, exactly one overlapping squash landed and the file on the
target was its version, with no conflict markers. The other three were
refused, each with `... conflicts with what landed on scale/RUN/main in
scale/RUN/overlap.txt; nothing landed` and a hint to merge. Their own
files did not land either. Every other branch landed with its file exactly
as written. The near-line edits all merged, every edit kept. The target
holds exactly one changeset per squash that landed.

**Reading it.**
- *With SQLite, the database is the limit, not the client machine or the
  server's CPU.* The machine was 56 - 69% busy, the server used 2.1 - 2.5
  cores, and lands per second fell as agents were added (79, 68, 59 on
  own branches), while the latency grew with the queue. On the same box
  with Postgres, the same runs did 72% more at 32 agents (117 against 68)
  and 64% more at 128 (97 against 59). SQLite takes one writer at a time,
  and every commit and land writes.
- *With Postgres, the shared machine is the limit.* It was 80 - 82% busy,
  and the `leep` processes used more CPU (2.6 - 3.2 cores) than the server
  (1.6 - 2.3), with Postgres taking the rest. Each cycle starts two
  processes and makes about 6 requests. A server on its own machine would
  go further than these numbers.
- *Own branches beat one branch* by 3% at 8 agents, 26% at 32 and 28% at
  128 (SQLite), and by 34% and 63% (Postgres). On one branch every land
  queues behind the others on the same ref. The client then brings its
  working copy up to the new head: 13 requests a cycle instead of 6,
  among them a full `GET /v1/files` listing of the target and 4
  `POST /v1/blobs/batch`. On a 100,000-file tree that listing would be
  15 MB for every land on a busy branch (see "Full checkout at 100,000
  files"). That figure is inferred from the requests counted here and
  the listing measured there, not measured as a land.
- *Server memory* rose over each server's life as history grew, to 659
  and 863 MB after the 128-agent SQLite runs and 752 and 841 MB after the
  Postgres ones, within the bounded caches described in "Server memory"
  above.

## Allocators tried

Two problems led here. Some benchmark runs are bimodal: about one run in
three to six serves half the pages a second, with the server's CPUs idle and
no steal. And in a long soak the land p99 climbs with the hours while
`malloc_trim` calls grow longer. This section records what was measured for
each allocator and why mimalloc was not taken, so nobody tries it again
without these figures. Each figure is from a single run unless it says
otherwise.

**The box.** A shared 8-vCPU Xeon at 2.6 GHz with 7.8 GiB, Linux 6.1,
Debian 12, glibc 2.36, transparent huge pages `madvise`, PostgreSQL 16.16 on
loopback.

**Builds.** `main` is Leep `main` 1102b86ac9e0 (git tree c8a546b4), release,
with its default two glibc arenas (`limit_malloc_arenas`). `mimalloc` is the
same tree with the crate `mimalloc` 3.7.3 (MIT; C library mimalloc 3.x) as
`#[global_allocator]` in `leep-server`, built with default features, and the
memory upkeep calling `mi_collect(true)` where it calls `malloc_trim(0)`. That
build was never on a ref.

**Soaks.** `leep-soak --duration 50m --seed N` (50 agents and 2 CLI agents,
think time 6 s, a GC every 1,000 s and a derive pass every 375 s, server
`--request-timeout 8s`, Postgres), one run at a time with nothing else
running. "Over bounds" is the soak's own measure: resident memory less the
derive caches' limits, the capped segment indexes and 160 MiB (blob cache,
pack cache, trim pace); the soak fails a run above 384 MiB at the end.
"Median / highest" are over the last ten minutes (59 samples). "In use" and
"RSS" are the medians of the server's `leep_malloc_bytes{state="used"}` and
its resident size over the last ten minutes, scraped every 10 s.

| Build | Over bounds at the end | Median / highest | Samples over 384 | In use | RSS | Land p99 | Per-minute p99, median by ten minutes |
|---|---|---|---|---|---|---|---|
| main, seed 2 | 378 MiB | 316 / 424 | 3 | 354 MiB | 609 MiB | 47.9 ms | 32, 42, 44, 52, 52 |
| main, seed 11 | 324 MiB | 305 / 386 | 1 | 338 MiB | 571 MiB | 57.9 ms | 32, 42, 51, 56, 70 |
| mimalloc, seed 2 | 755 MiB | 740 / 783 | 59 | 381 MiB | 1,016 MiB | 32.8 ms | 30, 34, 35, 32, 32 |
| mimalloc, `MIMALLOC_ALLOW_THP=0`, seed 2 | 579 MiB | 506 / 586 | 59 | 378 MiB | 791 MiB | 40.1 ms | 26, 35, 42, 40, 38 |

What is in use is about the same in all four. What differs is what each
allocator keeps resident beyond it: about 250 MiB for glibc, 410 for
mimalloc without huge pages, 635 with them. mimalloc kept the land p99 flat
for 50 minutes, but that is not enough to pass the memory limit. On main,
`malloc_trim` took 4, 15, 16, 27 and 27 ms a call by ten minutes (seed 11),
running 1, 16, 34, 54 and 58 times, which follows the climb in p99.

Why mimalloc holds more:

- mimalloc 3.x calls `madvise(MADV_HUGEPAGE)` on its arenas and then purges
  only whole 2 MiB pages, so as not to split them (`allow_thp`, default 2 on
  Linux). 600 of the 1,016 MiB resident were transparent huge pages
  (`AnonHugePages`). glibc asks for none, so with THP set to `madvise` it
  gets none. The crate's `no_thp` feature, or `MIMALLOC_ALLOW_THP=0` at run
  time, turns this off; it saved 225 MiB and was still 190 MiB over main.
- `mi_collect(true)` collects the calling thread's pages and purges the
  arenas. Free pages held by other threads, here the async workers, wait
  until those threads collect for themselves. The upkeep's trim therefore
  gave little back (0.4 to 13 ms a call, 4 to 8 calls per ten minutes), and
  its pacing, which waits for 64 MiB more to be free than the last trim
  left, then seldom fired. There is no call that collects every thread.

**Page runs.** A fresh server pinned to CPUs 0-1 pages a 200,000-path
tree 10,000 entries at a time with 16 clients, the client on other CPUs; a
run below 110 pages a second is slow (the slow ones served 68 to 84, the
others 130 to 190). Builds: Leep `main` a7c76d35, as is and with
tikv-jemallocator 0.6.1 (jemalloc 5.3.0) or mimalloc 0.1.52 (C mimalloc 2.x,
not the 3.x of the soaks) as `#[global_allocator]` in `leep-server`, default
features; `MALLOC_ARENA_MAX` set where named. A store copied from one
template, 15 s per run, 20 runs each:

| Setup | Slow runs | Pages a second, other runs |
|---|---|---|
| glibc, two arenas (main) | 1 | 135 |
| glibc, `MALLOC_ARENA_MAX=2` | 4 | 133 |
| glibc, `MALLOC_ARENA_MAX=8` | 0 | 138 |
| glibc, `MALLOC_ARENA_MAX=64` | 0 | 137 |
| jemalloc | 0 | 156 |
| mimalloc 2.x | 0 | 150 |

A store built by the server under test, 30 s per run, 10 runs each:

| Setup | Slow runs | Pages a second, other runs | Peak RSS, median / highest |
|---|---|---|---|
| glibc, two arenas (main) | 3 | 145 | 307 / 318 MiB |
| glibc, `MALLOC_ARENA_MAX=64` | 0 | 150 | 442 / 467 MiB |
| jemalloc | 0 | 171 | 357 / 399 MiB |
| mimalloc 2.x | 0 | 169 | 321 / 362 MiB |

**Why two glibc arenas give slow runs.** In glibc 2.36 a thread gets its
arena at its first `malloc` (`malloc/arena.c`, `arena_get2`). It takes one
from the free list if an exited thread left one there, or else a new arena
while fewer than the limit exist. Otherwise `reused_arena` walks the ring
from a static `next_to_use` and takes the first arena whose lock it gets
with a `trylock`. The thread keeps that arena for life; only a failed
allocation moves it. A tokio worker allocates in `rt.enter()`, before
`on_thread_start` runs. The thread that builds the runtime (our `main`
thread, which created arena 2) is still allocating while the workers pick.
The second worker then finds arena 2 locked and takes the first worker's
arena, and the two workers wait on one lock for the whole run. The wait
below builds the runtime on the process's own thread, which holds the main
arena, and lets it allocate nothing until every worker has started (up to
1 s), so the first workers take new arenas and the last the main arena.

**More arenas.** The same page runs on today's builds: Leep `main`
1102b86ac9e0, and "wait", which is that tree with the server building
its runtime on the process's own thread and waiting up to 1 s for the
workers to start (on `main` since eeee992e8487, "server: give each worker
its own arena before the first request"). The server ran on the CPUs
named, 15 s per run, with the setups in turns:

| CPUs | Setup | Runs | Below 110 | Mean | Other runs | Range | Server CPU idle |
|---|---|---|---|---|---|---|---|
| 2 | main, two arenas | 20 | 3 | 151 | 164 | 69 to 188 | 2.8 of 30 s |
| 2 | wait, two arenas | 20 | 0 | 161 | 161 | 140 to 179 | 2.1 of 30 s |
| 4 | main, two arenas | 20 | 14 | 104 | 117 | 83 to 124 | 13.2 of 60 s |
| 4 | wait, two arenas | 20 | 11 | 112 | 124 | 92 to 138 | 13.0 of 60 s |
| 4 | main, `MALLOC_ARENA_MAX=4` | 10 | 0 | 168 | 168 | 155 to 193 | 8.8 of 60 s |
| 4 | wait, `MALLOC_ARENA_MAX=4` | 10 | 0 | 232 | 232 | 205 to 259 | 5.7 of 60 s |

An earlier grid of 20 runs each on 2 CPUs gave main 7 slow runs and an
earlier form of the wait none, so main had 10 slow starts in 40.

On 4 CPUs the runs are not bimodal: every run is slow, because four workers
on two arenas share them however they are spread. Four arenas served half
as much again, and with the wait, which gives each of the four workers an
arena of its own, more than twice as much as main's default (232 against
104 pages a second). The wait has not been soaked with four arenas. Memory
decides, though. 50-minute soaks of `main`
1102b86ac9e0 with `MALLOC_ARENA_MAX` in the server's environment, the
server unpinned on the 8-CPU box (8 runtime workers), otherwise as above:

| Arenas | Seed | At the end | Median / highest | Samples over 384 | In use / RSS | Peak RSS | Land p99 | Per-minute p99, first / last ten minutes | `malloc_trim`, last ten minutes |
|---|---|---|---|---|---|---|---|---|---|
| 2 | 2 | 378 | 316 / 424 | 3 | 354 / 609 MiB | 725 MiB | 47.9 ms | 32 / 52 ms | 20 ms |
| 4 | 2 | **396** | 322 / 569 | 21 | 348 / 592 MiB | 845 MiB | 55.2 ms | 35 / 62 ms | 54 ms |
| 8 | 2 | 373 | 354 / 447 | 7 | 357 / 637 MiB | 835 MiB | 42.7 ms | 30 / 47 ms | 52 ms |
| 2 | 11 | 324 | 305 / 386 | 1 | 338 / 571 MiB | 718 MiB | 57.9 ms | 32 / 70 ms | 27 ms |
| 4 | 11 | 335 | 311 / 399 | 3 | 343 / 563 MiB | 735 MiB | 49.5 ms | 34 / 52 ms | 36 ms |
| 8 | 11 | **437** | 385 / 646 | 30 | 344 / 660 MiB | 919 MiB | 44.0 ms | 32 / 50 ms | 72 ms |

Of the four soaks with more arenas, two ended over the limit (bold).
Eight arenas gave a lower land p99 with both seeds, four only with seed 11.
Each arena keeps its own free memory, and `malloc_trim` has more to walk:
a call in the last ten minutes took 1.3 to 2.7 times as long as on main.
With four arenas and seed 2, the highest over bounds was 145 MiB above
main's (569 against 424 MiB) and the peak resident size 120 MiB above;
with eight and seed 11, 260 and 201 MiB above. Each row is a single run,
and main's own margin is small: with seed 2 it ended 6 MiB under the limit.

`MALLOC_ARENA_MAX=4` is worth setting for a server on a host with 4 or
more CPUs that mostly serves reads (pages of files, blame, search), where
it served half as many pages again in these runs, and that has memory to
spare. What it costs: of its two soaks, one ended over the limit, and that
one's highest over bounds was 145 MiB above main's. It is not the default.

The wait with the default two arenas, soaked like main (a release build of
the wait on 1102b86ac9e0, single runs):

| Build | Seed | At the end | Median / highest | Samples over 384 | In use / RSS | Peak RSS | Land p99 | Per-minute p99, first / last ten minutes | `malloc_trim`, last ten minutes |
|---|---|---|---|---|---|---|---|---|---|
| main | 2 | 378 | 316 / 424 | 3 | 354 / 609 MiB | 725 MiB | 47.9 ms | 32 / 52 ms | 20 ms |
| wait | 2 | 330 | 304 / 369 | 0 | 343 / 573 MiB | 676 MiB | 57.9 ms | 41 / 59 ms | 19 ms |
| main | 11 | 324 | 305 / 386 | 1 | 338 / 571 MiB | 718 MiB | 57.9 ms | 32 / 70 ms | 27 ms |
| wait | 11 | 319 | 299 / 373 | 0 | 351 / 576 MiB | 790 MiB | 52.4 ms | 31 / 61 ms | 21 ms |

Both passed. The land p99 was 10 ms higher than main's with seed 2 and
5.5 ms lower with seed 11. Each is a single run, and no seed was run
twice, so how much one seed varies is not known.

**A fixed mmap threshold.** glibc raises its mmap threshold as mapped
chunks are freed, up to 32 MiB, and its trim threshold with it, so big
buffers come to live in the arenas. `GLIBC_TUNABLES=glibc.malloc.mmap_threshold=N`
fixes it (and turns the raising off). The 2-CPU page runs above, Leep
`main` 1102b86ac9e0, 10 runs each:

| Setup | Slow runs | Mean | Other runs |
|---|---|---|---|
| main | 2 | 158 | 177 |
| threshold 1 MiB | 1 | 158 | 167 |
| threshold 4 MiB | 1 | 159 | 169 |

It does not stop the slow runs, which come from the arena a worker picks,
and the other runs were about 5% slower. It was not soaked.

**Not tried yet.** jemalloc in a soak.

## Analysis

Principle 5 (cost scales with the change, not the repository) holds for the
commit path.

- `create_changeset`: flat from 1k to 100k files. The cost is dominated by
  decoding, re-encoding and hashing the one 1000-entry leaf directory on the
  changed path; the other directories are untouched.
- `land`: a fast-forward is a few microseconds (two `is_ancestor` checks and a
  CAS). A replay is one three-way tree merge plus one `create_changeset`, about
  3-4 ms, independent of repository size and of how far the head moved (1, 10
  or 100 changesets) because the merge compares trees, not intermediate
  changesets.
- `diff`: flat at about 1 ms for 10k and 100k files, thanks to skipping equal
  subtrees by hash. The ~1 ms is again the 1000-entry leaf.
- `is_ancestor`: effectively constant (1.5-2 us) on linear histories up to
  100k; the skiplist works.
- `merge_base`: effectively constant (5-7 us) up to 100k. It was linear in
  the distance to the fork point (376 us, 12 ms, 112 ms) until it learned to
  find the deepest common changeset of the two first-parent chains with
  skiplist jumps. That answer is used whenever neither chain has a merge
  above it (tracked by the `last_merge-v1` derived kind), or when one side is
  a first-parent ancestor of the other. Histories with merges in between
  take the generation-ordered walk, which stops at the first changeset both
  sides reach and reads ahead in batches; it is linear in the changesets
  above the answer, not in history (see "Merge base" under "Real history:
  git/git").

- Path `log` and `last_change`: the path-history index (ADR 0013) turns the
  scan into lookups. The old walk read every ancestor (about 7.5 us per
  changeset here: 75-95 ms for 10k changesets whatever the number of matches).
  The index costs one lookup per *match*: 4 us for the newest change, 45 us for
  a path changed 10 times in 10k changesets, 9 us per entry when listing 1000
  matches (each entry reads its changeset and its parents' lookups). A path
  with no match is answered in 3 us, 20,000 times faster. Cost no longer depends
  on history length. The first query on a history derives the index, about
  36 us per changeset (0.4 s for 10k, oldest first, iteratively); later
  queries and new changesets pay only the new changesets. `author` and `extra`
  filters still apply to every changeset the path walk yields, and `log`
  without a path still scans.

What does not scale with the change:

- Merges: deriving the index for a merge diffs the second parent's history
  tree against the merge base's, so a merge of a branch that changed many
  paths (or merged mainline into itself, which makes its merge the last change
  of everything mainline brought) derives in time proportional to those paths.
  The benchmarks use linear histories and do not measure this; "Path history
  on Linux" does.
- `log` without `path` and the `author` or `extra` filters alone scan
  changesets linearly. Since ADR 0030 the scan reads them in batches, so on a
  database it costs a round trip per window of up to 256 changesets rather
  than two or three per changeset (see "Log without a path").

### Fixture note

A first version imported the whole repository as one root changeset. Then
`create_changeset` appeared to grow with size (0.5 ms, 2.5 ms, 17 ms for 1k,
10k, 100k files). The cause is that `create_changeset` loads each parent
changeset to validate it, and the memory store clones all of its changes. This
is a property of giant import changesets, not of the tree algorithm; a
backend that fetches the whole parent row pays the same. A repository
imported in one 100k-file changeset will have that cost on its first
children only.

### Optimization ideas (not implemented)

- `create_changeset` validates parents with `get_changesets` (one batched
  read since ADR 0031), which transfers the full parents, including all
  their changes. An `exists`-style `MetaStore`
  method (or a generation lookup) would make the check O(1) regardless of
  parent size. This needs a trait addition, so it is an ADR-sized change.
