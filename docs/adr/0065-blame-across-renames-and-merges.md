# 0065. Blame across renames and merges
Status: Accepted
Date: 2026-10-31

## Context
Blame followed first parents only and credited each line to the changeset
whose diff against its first parent inserted it. Compared with `git blame`
on ripgrep imported through `leep-git`, that was wrong in two common ways:

- **Renames.** About 130 lines of `crates/core/main.rs` were credited to
  "repo: move all source code in crates directory", the changeset that moved
  the file, because the walk stopped where the path first appeared. Git
  follows the file across the move.
- **Merges.** A line written on a branch and merged was credited to the
  merge, because the merge's diff against its first parent inserts it. Git
  credits the branch's changeset.

Leep already detects renames for `log --follow` (ADR 0016), and the blame
walk (index skipping, stretches, batched reads; ADR 0058 bounds it) is
fast for first-parent chains. Blames are cached as derived data, so cached
answers computed the old way must not be served for the new semantics.

## Decision
- **Semantics** (as git passes blame to parents). For a version of the file
  that differs from its first parent's:
  1. Lines the diff against the first parent's version keeps take that
     version's credit.
  2. For each other parent in order whose version differs from the first
     parent's, the lines still unexplained that the diff against it keeps
     take its credit.
  3. The rest are credited to the changeset.

  A version whose path does not exist in its first parent is a creation.
  If it is not a merge that took the file from another parent, and the
  changeset deletes some file, its diff against the first parent is
  searched for renames with `log --follow`'s detection and default
  threshold (`RenameOptions::default()`, whole files, no copies); a rename
  source takes the first parent's place in step 1. A version the same as
  its first parent's has that version's blame, as before. Differences from
  git: renames are not searched at other parents, and a merge whose file
  equals a non-first parent's still diffs against the first parent first
  (git passes everything to an identical parent); lines both parents hold
  then keep the first parent's credit.
- **Walks.** The first-parent walk is unchanged and finds the changers of
  one path down one chain. Among the changers it finds, merges (told apart
  by `last_merge-v1`, falling back to the changeset) and creations start
  further walks from the other parents and rename sources. A walk stops at
  the first changer an earlier walk of the same blame found, as it stops at
  a cached blame, so a merged branch costs its own changes plus a step into
  the main line. Walks start oldest first (by the generation of the
  changeset they start from), 16 at a time, iteratively; no history is
  recursed over on the call stack. The versions found form a
  graph, replayed oldest first by generation, in the existing windows of
  64 versions read while the previous window is diffed on several threads;
  a version is held only until the versions made from it are replayed.
- **Bounds.** A blame starts at most 1,024 walks below merges and renames.
  A bounded blame (ADR 0058) walks a merged branch with its own floor, the
  branch's newest indexed first-parent ancestor (rows are parent-closed, so
  everything below is indexed). The branches' un-indexed steps share one
  budget: what `--blame-scan-budget` leaves after the head's own
  un-indexed first-parent steps (charged by the steps down to that floor,
  an upper bound of what the walk examines). They are counted in the
  answer's `scanned` (`Leep-Index-Scanned`). Past either bound the newest
  merges not yet followed keep the lines they brought in, as before, and
  the answer is **not cached**, so a cached row is always the complete
  answer. *Amended 2026-12-26:* the answer says so in `cut` (below), with
  reason `walk_limit`; both bounds report that reason.
- **Progress past the bounds.** A version's blame is complete when no
  bound cut a merge or rename of it or of anything it is made from. The
  complete blame at each walk's start is cached (keyed by the start and by
  the version it reached), and a walk whose start has a cached row is not
  started, so it does not count against the 1,024. Because walks start
  oldest first, the walks a capped request does are the ones whose blames
  can be complete, and the next request starts its 1,024 above them: a
  blame needing `W` walks is complete, and cached, after about
  `W / 1,024` requests, each bounded as one is. Until then each request
  repeats the head walk and the replay. The `blame` read class (ADR 0060,
  `--read-concurrency blame=...`) is the operator's limit on how many such
  requests run at once. *Corrected 2026-12-26:* this said the class was
  not built yet and accepted only `off`; ADR 0074 built it, with a default
  of `max(2, cores)`.
- **Memory.** A long chain holds about two windows of versions, as before.
  A version's credits are kept until every version made from it by first
  parent or rename is replayed. *Amended 2026-12-25:* each other parent of
  a merge is folded into the merge when that parent is replayed, not when
  the merge is: the pair is diffed in the parent's own window (with the
  merge's version read for it), and the lines the diff keeps go into one
  accumulator per merge, which keeps for each line the credit of the
  lowest-numbered parent that keeps it. At the merge, the lines its first
  parent does not explain take the accumulator's credit: the same answer
  as applying the parents in order, whatever order they are replayed in.
  A line's credit is held as an index into the replay's list of changesets
  and the line there (8 bytes; the cached rows keep their format). Texts
  are kept from one window to the next only up to 64 MiB, those needed
  soonest first; the others are read again, by content hash, with the
  window that needs them. Every pair diffed is a pair diffed before, so
  answers and cached rows are unchanged.
- **Version limits.** *Amended 2026-12-26:* a blame compares versions of
  at most `--blame-max-bytes` (default 64 MiB) and `--blame-max-lines`
  (default 1,048,576 lines), whichever comes first, a version exactly at
  them included, so the work one blame does on one version is bounded by
  the limits rather than by the largest version in the file's history.
  - The bytes are checked from the file info, before the text is read. The
    lines are counted once the text is read, before it is diffed or its
    lines numbered; only a version larger in bytes than the line limit is
    counted, as a line has at least one byte.
  - The blamed version past them: the blame is refused (`Invalid`, 400),
    naming the file, its size or lines, and the limit, unless its complete
    blame is cached (at the changeset or at its newest changer), which is
    the answer as before.
  - A version further down past them, whether reached by first parent, as
    a rename source or as another parent of a merge, is not compared with
    anything: the lines that would have come from it stay credited to the
    version made from it, and nothing made from it is complete, so the
    answer is not cached, nor a checkpoint or a walk's start above it. The
    answer says so in `cut`, with reason `too_large`.
  - The blame warmer (ADR 0083) leaves no row for a version past them or
    one made from such a version, so a warmed row is always the one a
    request would cache.
- **`cut`.** *Amended 2026-12-26:* `/v1/blame` answers carry
  `cut: {reason, at}` when the blame is incomplete, and leave it out when
  it is complete (as older servers do, where it means not known). With
  cuts of both kinds the reason is `too_large`, as asking again does not
  change it; otherwise `walk_limit`, which the next request goes past.
  `at` is that reason's changesets, sorted by id, the first 16: for
  `walk_limit` the parents whose history was not walked, for `too_large`
  the changesets where a version past the limits was met. Both are sets of
  the graph, not of the order walks or windows ran in, so the same history
  and cached rows give the same `cut`. `leep blame` prints it on stderr and
  exits 0; the MCP tool `leep_blame` puts it above the lines.
- **Non-UTF-8 versions.** One on the blamed file's first-parent line fails
  the blame (`Invalid`), as before. One reached through a merge or rename
  is not followed: the merge keeps those lines.
- **Derived data.** The cache moves from `blame` to `blame-v2` (same key and
  encoding, new meaning). `blame` is listed as a retired kind:
  `repair drop --kind blame` and `upgrade-index --drop-retired` delete its
  rows, and no current server reads it.

## Consequences
- Blame credits match git's in the measured cases: lines of a moved file go
  to the changesets that wrote them, merged lines to the branch changesets.
- **Cost.** A linear history costs what it did, plus one batched
  `last_merge-v1` read per batch of walks. A changed merge costs one more
  diff and a short walk per other parent; a creation that deletes something
  costs a tree diff and rename detection, as `log --follow` does. Rename
  detection is skipped for root creations and for changesets that delete
  nothing.
- **Upgrade.** The first blame of each file after the upgrade is computed
  again (no warming needed). Old servers keep reading and writing `blame`
  beside new ones; drop it once they are gone.
- **Determinism.** A complete blame depends only on history: a walk that
  stops at another walk's changer or at a cached row reaches the same
  version it would by walking on. Incomplete answers are never stored.
- `/v1/blame` is unchanged but for `cut` (*amended 2026-12-26*): absent
  on a complete blame. `origin_line` is the line in the crediting
  changeset's version, which may be under the file's old name.
- **Diff timeout.** Diffs past `DIFF_TIMEOUT` (500 ms) settle for a correct
  but less minimal answer, which only blurs which changeset gets a line's
  credit. Diffs against merged branches are now diffs too, so this happens
  more often, and `verify`'s note that a blame row "differs from a
  recomputation but is consistent with the file" applies to more rows; it
  stays a note, not a problem.
