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
followed there. At each version it diffs the version against each parent's
version in the graph (the first parent's or the rename source, then the
other parents' in parent order; a parent whose version equals the first
parent's is not in the graph, and a parent without the file is not
followed). Each run of changes between kept lines is one block, as a hunk
of `diff -U0` is, so lines inserted beside deleted ones come from them.
For each span the diff says whether it changed (a change in it, or lines
deleted inside it) and which parent lines it comes from: a span that
starts or ends inside a changed block takes the whole block, as git does.

- A parent the spans are unchanged in explains them all: the walk follows
  the first such parent only, with the spans mapped there, and the
  version is not an entry. For a merge that took the range from one side
  this is `git log -L`'s rule; for a version with one parent it is a
  change elsewhere in the file.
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
A page ends after `limit` entries (default 100, at most 1000), 64 MiB of
versions read, 5 s, or 4 MiB of range text, checked between versions, and
always after at least one version's step, so each `next` differs from the
cursor it answers. A page builds the graph again, which costs what a cold
blame's walk does (about 300 ms for main.rs on a release build), so its
reads are bounded whatever the cursor says. A version over 16 MiB is not
read: its line ends with a `too_large` stop. A version that is not UTF-8
ends with `not_text`. A version whose merge or rename blame's bound of
1,024 walks cut ends with `walk_limit`. Over 64 versions open at once, or
16 separate spans in one, the newest arrivals end with `too_many_lines`
(the bound also keeps a cursor under its 4,096 characters; if one still
does not fit, the oldest open versions end the same way until it does).
A stop is reported in `stops` with its changeset; an entry whose parents'
versions all stopped shows its lines whole without `created`.

A version too large to diff in time costs one page: its diffs hit the
500 ms deadline and fall back to `similar`'s coarser diff, which may call
more of the range changed than a full diff would, never less; the page
then ends at the 5 s check, and the next page goes on below it.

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
for each version a cursor names, and for each version and parent it reads.

### Freshness
A blame-class read (`read_limits`: `/v1/log/{id}/lines` takes a `blame`
permit) under the index policy of ADR 0058, but never answered at an older
changeset: `stale-ok` would answer for another version of the file, whose
line numbers are not the ones asked for. A query whose index is too far
behind is a 503 with `Retry-After` as for blame.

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
  prints its numbers and `leep show -p ID`.
- `-n` counts entries and is the page size asked for, so the server stops
  walking at it. A cursor answered with itself stops the CLI with an
  error after it prints what came. Nothing is written but the output, so
  an interrupt between pages leaves nothing behind.
- The CLI asks only a server that lists `line-log` in its features (the
  version headers of ADR 0120, else `GET /v1/ready`), and says that `leep
  log -L` needs a newer server otherwise; it never falls back to reading
  the versions itself.

