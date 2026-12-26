# 0144. The history of a range of lines
Status: Accepted
Date: 2026-12-25

The server half (the endpoint, the walk and its bounds) and the client
half (`leep log -L`).

## Context
`git log -L START,END:FILE` and `git log -L :NAME:FILE` answer "who changed
these lines, and how" in one command. In Leep the nearest answers are
`leep blame`, which names only each line's last writer, and `leep log
--follow FILE`, which lists every change to the file: 110 for
`crates/leep-server/src/main.rs`, where the function `run_command` has 17.
An agent asked why a function looks as it does reads all 110 diffs, or
blames, reads one diff, blames again at its parent, and so on. Blame
already builds the graph a range's history needs (the file's versions
through renames and merged branches, ADR 0065), and has bounds and a
read class for it (ADR 0074, ADR 0078).

## Decision
`GET /v1/log/{id}/lines?path=P&start=S&end=E[&limit=N][&after=CURSOR]`
answers `LineLogResponse`: the changesets that changed a line of `S..=E` of
file `P` at `id`, newest first, each with the parts of the range it changed
as they read before and after it (`LineRange`), the file's name there and,
across a rename, its name in the parent (`from`). Lines count from 1.
Nothing is stored. The endpoint is additive; servers that have it list
`line-log` in `features`, and an older one answers 404 without Leep's
route header.

### The walk
It builds blame's graph of the file's versions at `id` (`blame_graph`,
production cuts, its result cache off) and goes down it by generation,
newest first, keeping for each version still to visit the line spans
followed there. At each version it diffs the version against its parents'
versions in the graph, one at a time (the first parent's or the rename
source, then the other parents' in parent order; a parent whose version
equals the first parent's is not in the graph, and a parent without the
file is not followed). Each run of changes between kept lines is one block, as a hunk
of `diff -U0` is, so lines inserted beside deleted ones come from them.
For each span the diff says whether it changed (a change in it, or lines
deleted inside it) and which parent lines it comes from: a span that
starts or ends inside a changed block takes the whole block, as git does.

- A parent the spans are unchanged in explains them all: the walk follows
  the first such parent only, with the spans mapped there, does not read
  the parents after it, and the version is not an entry. For a merge
  that took the range from one side this is `git log -L`'s rule; for a
  version with one parent it is a change elsewhere in the file.
- Otherwise the version is an entry, shown against its first readable
  parent, listing only the spans that changed, and the walk follows every
  parent into the lines the spans come from there.
- A version with no parent version created the file: its entry has the
  spans' lines whole and `created`.

A version reached by two lines of history (the fork below a merge both of
whose sides changed the range) is visited once, with the union of both
lines' spans, because the walk goes by generation and every version's
parents have lower ones. So each changeset is at most one entry, and a
chain of merges costs one visit per version, not one per path to it. The
tests check a diamond and a chain of 40 merges.

The walk uses blame's diff (`similar`'s Myers on numbered lines, 500 ms a
diff), so `leep log -L` and `leep blame` agree on which changeset wrote a
line.

### Bounds
What one request can cost is bounded by these, chosen so that Leep's own
history never meets them and a request stays far inside the 25 s request
timeout and a few hundred MiB of memory:

- **Versions.** A version over 16 MiB or 1,000,000 lines is not diffed:
  its line of history ends with a `too_large` stop (at the asked
  changeset, 400). The line diff's memory grows with lines (the diff
  numbers each line, keeps a table of distinct lines, and Myers' arrays
  take 16 bytes a line of both versions), so lines bound it where bytes
  do not: 16 MiB of empty lines is 16 million lines. Leep's largest file
  has 4,095 lines and 180 KB.
- **Parents.** A version's parents are read and diffed one at a time,
  first parent first, and only until one leaves the spans unchanged (that
  one explains them, and the rest are not read). At most four are read
  and followed; when none of them explains the spans, the others end
  with `too_many_parents`. A 200-parent merge
  of 8 MiB versions therefore reads at most four of them.
- **A page.** A page ends after `limit` entries (default 100, at most
  1000), 64 MiB of versions read, the asked one included, 5 s, or 4 MiB
  of range text as JSON sends it. Bytes and time are checked before each
  version is read, and an entry is sized before it is built: a version
  whose next read would pass 64 MiB or come after 5 s, or whose entry
  would pass 4 MiB, is left open for the next page. The page's first
  version always completes, so every page makes progress and every `next`
  moves on; that one version is the only way past the bounds. In bytes it
  reads itself and four parents, so a page reads at most 64 MiB, or 96 MiB
  when its first version, its four parents and the asked one are each
  16 MiB. In time it adds its diffs: at most four, each cut at 500 ms
  (`similar`'s deadline, after which it gives a coarser diff, which may
  call more of the range changed, never less). Building the graph comes
  before and is bounded as a cold blame's walk is (about 300 ms for
  main.rs on a release build); every page builds it again, so a page's
  cost does not depend on what the cursor says.
- **An entry.** An entry whose text would pass 10,000 lines, both sides
  together, or 1 MiB as JSON sends it (a control character is six bytes
  there) carries the ranges' numbers without their text and says so in
  `text_omitted`; the client names the changeset and points to `leep
  diff`. The size is worked out from the versions before any line is
  copied, so a whole file of 16 MiB costs no more than a small range.
- **Open lines.** Over 64 versions open at once, or 16 separate spans in
  one, the newest arrivals end with `too_many_lines` (the bound also keeps
  a cursor under its 4,096 characters; if one still does not fit, the
  oldest open versions end the same way until it does).

Other stops: a version that is not UTF-8 ends with `not_text`, and a
version whose merge or rename blame's bound of 1,024 walks cut ends with
`walk_limit`. A stop is reported in `stops` with its changeset; an entry
whose parents' versions all stopped shows its lines whole without
`created`. A version's stops are recorded only when its step completes,
so a version left open for the next page reports its parents' stops
there, once. A version a parent explains reports none of its parents'
stops: not `too_many_parents` for those past the fourth, which are not
read, and not a `not_text` or `too_large` of a parent read before the
explaining one. Its lines came from the explaining parent whole, so
nothing of the range was cut, and a stop there would tell the client the
history is incomplete when it is not.

Measured on a release build (leep-derive's ignored test
`line_log_peak_memory`), the costliest request these bounds allow (a
16 MiB file of 1,000,000 distinct lines, mostly control characters, asked
for whole at a merge of four parents whose versions, also 16 MiB, differ
in every line) read 76 MiB, took 3.4 s, and raised the process's peak
memory by 301 MiB. That is the five texts, plus, for one diff at a time,
the numbered lines, the table of 2 million distinct lines and Myers'
arrays. Its one entry carried numbers only (1,123 bytes of JSON).

Blame reads such merges its own way: each parent's version is a version
of blame's graph, read in windows of 64 versions or 32 MiB, and each other
parent is folded into the merge when it is replayed (ADR 0065).

*Amended 2026-12-26:* a page whose estimate (the texts it may read, at
most `MAX_BYTES_READ` and one step past it, plus one step's diffs) is
past 16 MiB reserves it from the blame memory budget once, after its
graph, and is refused with the `blame` class's `503` when there is no
room, rather than wait (ADR 0065).

### The cursor
The cursor is `cursor.rs`'s (kind `LineLog`), bound by fingerprint to
`(id, path, start, end)`, and holds the open versions as
`(changeset, path, spans)`. It is untrusted. Before any of it is used, the
request is checked as a new one (the range against the file at `id`), and
then each open version must be in the graph this request built for `(id,
path)`, named once, readable by the caller, with 1 to 16 sorted, disjoint,
non-empty spans, at most 64 versions in all; a span past its version's end
is refused when that version is read. Anything else is 400 `bad cursor`.
So a cursor made for another file or changeset, or made up, can only name
versions of this file's history, which the request itself may read.

### Who may read
There are no per-path read rights today (ADR 0112 limits writes only),
so the endpoint reads what blame reads, under blame's read class and the
read role. The one check is `leep_derive::reads::may_read(principal, at,
path)`, moved from `review_overlaps.rs` and given a `ReadAt` of a ref name
or a changeset (this walk has no ref name). It answers yes; it is the place
to narrow when per-path reads exist. The line log calls it for the request,
for each version a cursor names, and for each version and parent before it
reads it.

### Freshness
A blame-class read (`read_limits`: `/v1/log/{id}/lines` takes a `blame`
permit) under the index policy of ADR 0058, but never answered at an older
changeset: `stale-ok` would answer for another version of the file, whose
line numbers are not the ones asked for. So the answer has no
`answered_at` or `behind`. A query whose index is too far behind is a 503
with `Retry-After` as for blame.

### Against git
On Leep's own history (626 commits, 59 merges, at git `816968f7`), 200
cases drawn with seed 144 from `.rs` files weighted by their number of
changes, half random ranges of 1 to 31 lines and half whole functions, were
asked of a release server and of `git log -L S,E:FILE --no-patch` at the
same revision. 191 listed the same changesets in the same order. Of the
nine others:

- Two list the same changesets in another order. Leep orders by
  generation; git's line-log walk orders by commit date as it pops
  commits, so a side branch's commits can come before older main-line
  ones.
- Six differ by one or two changesets because the two line diffs align
  some line differently: a closing `}` that git keeps and Leep counts as
  rewritten, or the reverse. In each, `git blame` and `leep blame` of the
  same lines credit different changesets at exactly those lines, so the
  line log agrees with its own blame.
- One (lines 27 to 50 of `crates/leep-derive/src/lib.rs`) lists the
  file's creation in git only: git's diff of `60dd8882` pairs the lines
  it deleted (the generated `add` function) with the range, so its walk
  goes on into them; Leep's diff aligns the deletion elsewhere, and the
  range's lines are inserted there. Both blames agree on every line.

The whole of main.rs (4,095 lines) lists the same 108 changesets as git,
in 6 pages (the 4 MiB bound), in 0.7 s. The repository test
(`leep-git/tests/line_log_git.rs`) builds a history in git with unique
lines, so the two diffs cannot align differently, with edits, a rename and
twelve merged branches, imports it, and checks that 60 random ranges list
the same changesets as `git log -L`.

## Consequences
- An agent gets a range's history in one call per page, and one entry per
  changeset that changed it, with only the changed parts.
- Every page repeats the graph walk; caching the graph is left out.
- Entries follow blame's diff, so on a line two diffs align differently
  the list can differ from git's, as above.
- Left out: several ranges in one request, other diff shapes for merges
  (git's `-m` or combined diffs), copy detection, and the working copy.

## The client
`leep log -L START,END:FILE`, `START,+N:FILE` and `:NAME:FILE` ask the
server and print what it answers (docs/CLI.md, "The history of a range of
lines"); no version is downloaded, except the file at `REV` once for
`:NAME:`.

- A name is found with `leep diff --functions`' reader (ADR 0143): by full
  path, else `kind name`, else bare name; more than one match at the first
  of those that matches is refused with the list, as is a file it cannot
  read, with its reason. Rust only: any other file is refused, never
  guessed at.
- Each entry is `leep log`'s header and one block in ADR 0142's format,
  built from the ranges the server sent: a hunk per part holding the whole
  part, as `git log -L` prints it, its paths quoted and its messages
  escaped as `leep log` and `leep diff` do. An entry sent without its text
  prints its numbers, a line saying the text is left out, and
  `leep diff ID -- PATH`, its path from the current directory and quoted
  for a shell. A stop two pages carry is printed once.
- `-n` counts entries and is the page size asked for, so the server stops
  walking at it; output that ends there with a cursor says on stderr that
  there may be more (the server stops before it knows whether the open
  versions hold any), so the first page is not taken for the whole
  history. A
  cursor the server already gave in this command stops the CLI with an
  error after it prints what came. Nothing is written but the output, so
  an interrupt between pages leaves nothing behind.
- The CLI asks only a server that lists `line-log` in its features (the
  version headers of ADR 0120, else `GET /v1/ready`), and says that `leep
  log -L` needs a newer server otherwise; it never falls back to reading
  the versions itself.

