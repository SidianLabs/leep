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
    answer says so in `cut`, with reason `too_large`. A version past the
    byte limit stops the walk there; one past the line limit is known only
    once read, so the walk and the replay go on below it although the
    answer cannot use what they find.
  - Complete rows cached before the limits were lowered are still used,
    also below the asked version, so such a blame can answer without a cut
    where a server with an empty cache reports one; the row is right.
  - The blame warmer (ADR 0083) leaves no row for a version past them or
    one made from such a version, so a warmed row is always the one a
    request would cache.
- **Memory budget.** *Amended 2026-12-26:* the limits bound one version;
  how many versions a replay holds at once is bounded by its windows, and
  how many replays run at once by the read class and the flight slots.
  `--blame-memory` (`LEEP_BLAME_MEMORY`, default 1 GiB, `0` turns it off)
  bounds what the large replays hold together.
  - **The estimate.** Once the graph is walked, a replay's need is
    estimated from the graph's file infos and the asked version's bytes
    per line `b` (its size over its lines, counted from its text; a
    version's lines are taken as its size over `b`, at most the line
    limit). The replay's windows are planned from the sizes as the replay
    plans them, and the costliest window counts: one and a half times the
    texts it and the next window (read meanwhile) hold, as a text read is
    for a while there twice, plus 160 bytes per line of every pair it
    diffs, a version counted once per pair it is in, since every diff task
    numbers the texts it diffs and a merge's text is diffed with each
    other parent folded into it. To that come 8 bytes per line of every
    version whose credits are held and 12 per line of every open merge
    accumulator, at the most of both over the replay order, and the asked
    version's text plus 160 bytes per line for the blame built at the end.
    The per-line costs were fitted to the measured peaks of long chains,
    octopus merges and branchy histories, which the estimate is at or
    above.
  - **Diffs in groups.** Each version's lines are estimated, so an older
    version with shorter lines than the asked one has more than counted:
    up to `b` times as many (lines of one byte), at most the line limit.
    So the replay does not trust the estimate for its diffs. Once a
    window's texts are read, each pair's lines are counted, both sides,
    and the pairs are diffed in consecutive groups whose lines at 160
    bytes fit what the window's texts leave of the estimate's costliest
    window; a pair larger than that is a group of its own. A version is
    applied as soon as the group with its last pair is diffed, and those
    diffs are dropped. A window whose lines are as estimated fits and is
    one group, as before; a window whose texts could not pass the room
    even at one byte a line is not counted. One pair is at most two
    versions at the line limit: 320 MiB at the default.
  - **What can still go past the estimate.** The credits held for
    versions still to be made from (8 bytes a line) and the merges'
    accumulators (12 bytes a line of the merge) are kept outside the
    groups, and their lines are estimated as above. Which versions are
    held at once is known from the graph and counted; only their lines
    can be more. So the replay can go past its estimate by at most 8
    bytes for each line beyond its estimate of every version whose
    credits are held at once, and 12 for each such line of every merge
    accumulating at once: with the default line limit, at most 8 MiB per
    held version and 12 MiB per open accumulator. The asked version's own
    lines are counted, not estimated, and a version past the limits is
    not compared and adds nothing.
  - **Read before anything is reserved.** Outside the budget besides
    those: the asked version's text, read to count its lines before the
    estimate (one version per `blame` permit, dropped once counted), and
    a line-log page's top text, read to check the range before the page
    reserves, and counted in what it reserves (one version per request,
    under its `blame` permit). The blame warmer reads nothing before it
    has room: it estimates each pair from the two sizes, the old
    version's lines (its cached blame has one per line) and the new
    one's as its size over the old one's bytes per line (32 bytes after
    a version without lines), and reserves
    that before it reads the two texts; once read, a pair past the
    estimate takes the rest, if free, or is skipped.
  - **Small replays take nothing.** A replay estimated at 16 MiB or less
    reserves nothing, so a small blame never queues behind a large one.
    Its diffs run in groups that fit 16 MiB less its window's texts, or
    one pair at a time. So one small replay holds at most its texts and
    16 MiB, or, where one pair is larger, its texts and that pair: 336
    MiB at the default line limit, plus credits and accumulators past
    their estimate as above. Each runs under a `blame` read permit, its
    request's or the one its flight keeps (ADR 0078), so at most the
    class's permits run at once: at the default `max(2, cores)`, 128 MiB
    on 8 cores and 32 MiB on two as estimated, and at most 2.6 GiB and
    672 MiB if every one meets a pair of two versions at the line limit,
    beside a 1 GiB budget. With the class `off` nothing bounds their
    number, as nothing bounded blames before. The estimate is made only
    when the graph's bytes alone say the replay may not be small, and the
    asked version is read for its lines only then.
  - **A large replay reserves its estimate** (in KiB units on one
    semaphore) before the replay and holds it to the end, failure or
    drop included. An estimate larger than the budget reserves the whole
    budget, so it runs alone.
  - **Waiting.** A detached blame (one that holds a flight slot) with no
    room waits in the semaphore's queue. Once it is queued it gives its
    `blame` read permit back, and does not take it again, so waiting
    blames do not fill the class: the class bounds admissions and walks,
    the slots bound the blames waiting, and the budget bounds the
    replays. A request asking for the same blame joins the waiting flight
    and gives its permit back too. The wait ends with the reservation,
    when nobody waits for the flight any more, or when the server stops;
    the last two answer the class's `503` (`Leep-Refused: read-class`,
    `Retry-After: 2`).
  - **Inline blames are refused, not queued.** A blame that runs in its
    request (no flight slot free) keeps its permit, so it may not wait:
    with no room it gets the class's `503`, before the walk where the
    asked version alone says so, else after it.
  - **The warmer and the line log never wait.** The blame warmer (ADR
    0083) estimates each pair it extends and skips it when the budget has
    no room at once. A line-log page (ADR 0144) reserves its estimate once,
    after its graph, and is refused with the class's `503` when there is
    no room, so it never holds weight while waiting for more.
  - **verify recomputes without a budget.** `verify` recomputes one
    blame at a time, in a process of its own and without a budget,
    bounded by the limits and the windows; if it ever runs inside the
    server, it needs the budget and must not queue in front of requests.
  - Refusals count in `leep_read_class_shed_total{class="blame"}`; waits
    in `leep_blame_memory_waits_total`; the budget and what is reserved
    are the gauges `leep_blame_memory_budget_bytes` and
    `leep_blame_memory_reserved_bytes`.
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
  is not followed: the merge keeps those lines. *Amended 2026-12-31:* only
  the blamed version itself failing fails the blame. One below it on the
  first-parent line is not followed either, like a rename source: the
  version made from it is credited as if it had no such parent (its own
  lines, or a good side's where a merge's side keeps them), as `log -L`
  (ADR 0144) ends them there. A version that is not UTF-8 counts as
  complete, as nothing below it is followed: a cut or a version past the
  limits below it costs no line, while one above or beside it is still a
  cut. Walks below such a version are still made: they count towards the
  walk limit and are made again by each request, as the version is never
  cached, so a file with very many merges below such versions can stay
  incomplete through the walks they take from the others. The answer is the same wherever a request starts, so it is cached
  and checkpointed like any other. Nothing is added to `cut`, whose reasons
  name the server's limits, as for a rename source or merge side that is
  not text. Credits change in two cases besides blames that used to fail:
  a merge's side, or a rename's source, whose last version is good and an
  older one is not UTF-8 was itself failed and so not followed (the merge
  or renamed file kept the lines); it is now followed. Rows of `blame-v3`
  written by builds of main from 29 December 2026 until this change may
  hold the old credits: such a server runs `repair drop --kind blame-v3`
  once no older server runs. The kind is not renamed: `blame-v3` came to
  main on 29 December 2026, and only builds of main since then wrote it.
- **Derived data.** The cache moves from `blame` to `blame-v2` (same key and
  encoding, new meaning). `blame` is listed as a retired kind:
  `repair drop --kind blame` and `upgrade-index --drop-retired` delete its
  rows, and no current server reads it. *Amended 2026-12-28:* the cache is
  `blame-v3`, and `blame-v2` is retired the same way. When the newest changer
  was on a merged branch that had itself merged main (that merge, or an edit
  after it that did not reach main's file), the walk took the branch's
  ancestors for the first-parent chain's, could go on down the branch, and
  credited lines to a changeset there that never had them.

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
