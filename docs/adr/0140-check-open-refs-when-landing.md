# 0140. Check open review refs when landing
Status: Accepted. Amended 2026-12-25: `count` holds how many files the
refs share ("Decision"). Amended 2026-12-26: `GET /v1/review-refs` names
the open refs that change a path ("Which refs change a path").
Amended 2026-12-27: a ref whose tip the default ref holds as the server's
copy is held; one it only claims to rework is named with `reworked` and
left out of the notices (ADR 0154).
Date: 2026-12-24

## Context
Many agents work on one codebase, each on its own review ref. Session
notices (ADR 0096) tell a session about other live sessions on its files,
but only while both run with a session and a coordination store, and they
end when a session lands. Two review refs that change the same files learn
of each other only when the second lands on the default ref and conflicts,
after both were reviewed. Every reader can already find this out: grants
limit writes only (ADR 0112), so any token lists refs, reads the ref log
with its actors and diffs any two revisions. Nobody does it by hand.

## Decision
- **A land on a review ref names the other open review refs that change
  its files.** After the land's answer is decided, the server compares the
  paths the landed ref changes against its fork from the default ref
  (`--default-ref`) with those of every other `review/` ref, and adds at
  most three `review_ref` notices to the answer: the other ref's name
  (`untrusted.title`), who last moved it (`principal`) and up to five of
  the paths both change (`untrusted.paths`, `untrusted.path` the first),
  the most recently moved ref first. `count` holds how many files they
  share, so a client can say how many went unnamed (amendment of
  2026-12-25; a server before it leaves `count` out). Each ref's list is
  one diff page of its first 2,000 changed paths in path order, so files
  shared past that are not counted. No session or coordination store is
  needed; `Leep-Notices: off` leaves them out like the other notices.
- **Left out.** Lands on the default ref and on refs outside `review/`; refs
  not moved for 14 days; past the 200 most recently moved; refs below or
  above the landed ref in one stack; refs the default ref holds, directly
  or by a squash (ADR 0129); a ref that moved since it was worked out (its
  head is read again before it is named); and a ref whose history cannot be
  read, which drops that ref only, is logged once per head and is tried
  again after five minutes. A ref found held by the default ref after it
  was worked out is remembered as such, so later lands do not ask again
  until it moves; it stays left out until then even if the default ref is
  moved back below it. The same set of overlaps is told to a ref once, until it
  changes.
- **Squash holds count only once the store knows them all.**
  `Repo::merge_bases` counts what squashes hold only once
  `squash-held-complete-v1` is set (ADR 0129); before that, in any store, a
  ref whose work landed on the default ref only through a squash is not
  seen as held, and can still be named until the ref is deleted or the
  flag is set.
- **Visibility goes through one check.** `may_read(principal, ref, path)`
  answers yes for every reader today, since every reader may already read
  this. If reads are ever narrowed, a ref or path it refuses is left out
  without a word, never as "someone else": that would tell that it exists.
  Private review refs (ADR 0130, proposed) are planned in tables of their
  own, served by a `Repo` that shares no caches with the ordinary one, so
  the ordinary listing never holds them and this cache never holds their
  paths.
- **Memory only, worked out on demand.** Each ref's changed paths (at most
  2,000) are kept per head in a cache with a byte limit
  (`--review-overlap-cache-bytes`, 32 MiB by default, 0 turns the feature
  off), least recently used first out, and the diff is read only as far as
  the paths kept: only a ref's first 2,000 changed paths, in path order,
  are compared, so an overlap on a path past the cut is not named. Nothing is persisted, so nothing changes format. An
  answer that holds only for now (the default ref does not exist yet) is
  not kept. A ref not held (after a restart, after eviction, after it
  moved) is queued and worked out in the background, at most two at a time,
  each taking a free `log_filtered` read permit (ADR 0060) or stopping
  until a later command asks again, and stopping at shutdown. Its overlap
  then shows on a later command, not this land.
- **A land never waits for it past 50 ms.** The landed ref's own paths are
  worked out within the answer's budget; past it the answer goes without
  notices, counted as `timeout`. The answer itself is never changed. The
  step runs after the land's other follow-ups (sessions, review requests)
  have started, so a client that leaves during the wait costs only these
  notices.
- **`GET /v1/refs/{name}/overlaps`** answers the same comparison for a
  ref's current head, without the "told once" memory, with `pending` while
  some refs are still being worked out. `pending` can stay true for as
  long as the server is busy or the default ref does not exist, so a client
  limits how long it asks. It counts against the `log_filtered` read
  class, like `/checks` and `/culprits`. The server lists
  `review-overlaps` in its features.

## Consequences
- Two agents changing the same files on review refs hear of it at their
  next land, before review, without declaring sessions.
- Only paths are compared, not lines: two refs editing different parts of a
  file are named too. The notice says which files, and the agents decide.
- A server's cache covers the refs it was asked about; with coordinated
  lands (ADR 0056) the answer is made on the ref's leader, whose cache
  fills from the lands it leads.
- An overlap first seen by the background shows on the next command, and a
  ref the default ref took after it was worked out is checked again before
  it is named; the fork used for a cached ref is the one when it was worked
  out, so a default ref that moved since can make the list a little stale.
- Metrics: `leep_review_overlaps_cache_bytes`, `_cache_entries`,
  `_misses_total`, `_computed_total` and `_omitted_total{reason}`.

## Amendment (2026-12-25): files the default ref already has

A ref's work can reach the default ref without its history and without a
squash: `leep_resolve_and_land` lands a new changeset, a cherry-pick or the
same edit made again lands another. The ref then looked open, and every
land on a review ref touching those files was told of it.

A shared file now counts only when the default ref's head has it otherwise
than the other ref's head: another content or another kind, where a file
absent from both is the same. The notices are first worked out exactly as before this amendment: the
candidates, whether each is still open, at most three. Only then are
their shared files compared, at most 64 per answer (`MAX_COMPARED`)
however many refs there are. Each side is read in one batch
(`Repo::files_at`): the head's root tree, then one batched tree read per
directory level of the deepest shared path. The default ref's files
already read are kept for the rest of the answer, so it is read once per
ref that brings paths not read yet: an answer reads at most one root and
one batch per level for each ref compared, and as often for the default
ref. A ref left with no file gives its place to the next candidate, found
and compared the same way. Everything after the first step runs under a
limit measured from when the answer began: four fifths of the land's
budget (40 ms of the 50 ms) for a land, 500 ms for `GET
/v1/refs/{name}/overlaps`, which no land waits for but `leep status` gives
2 s. Past the limit nothing waits: the notices go out as the first step
made them, less the refs a finished comparison left out, so the land's
own timeout fires only where it would without comparisons. A file past
the bound, one whose read fails, or one not read by the limit counts, so
the notice stays when nothing is known. A ref with
no file left is not named this time; nothing is cached, as the default ref
can move.

A file the default ref has exactly as the other ref has it is left out
even while the asker changes it too: the asker's land then meets that
content on the default ref, as a conflict or a merge, so the overlap is
no longer with work in flight.

## Which refs change a path (amendment of 2026-12-26)
`leep who <path>` names the sessions working on a path, but not the review
refs that change it, though the overlap cache already holds each ref's
changed paths. `GET /v1/review-refs?path=p&limit=n` answers them from the
same cache, by the same rules:

- **Named.** Every `review/` ref the cache holds at its current head,
  moved in the last 14 days, whose changed paths hold `p` or a path below
  it (`p/...`; a neighbour that only starts with `p` is not below it), the
  most recently moved first, at most `limit` (20 by default, at most 200).
  Each with its head, who last moved it (`actor`), when (`moved_at`), up to
  five of its files there (`paths`) and how many (`count`). A ref not held
  yet is queued as for the notices, and the answer says `pending`; so does
  a ref that moved between the listing and its check.
- **Left out.** As for the notices: a ref the default ref holds (found by
  `Repo::merge_bases`, and then remembered as such until it moves), and a
  ref whose every file there the default ref's head already has as the ref
  has it. The comparison is as above, but with a limit of its own: up to
  1,000 files per answer, so one large directory does not leave the other
  refs uncompared. A file past it, or not read in time, is named and
  counted in the entry's `uncompared`, so `count` is then an upper bound.
  A ref or file `may_read` refuses is left out without a word, and not
  counted in `more` or `cut` either; what is compared and kept is the same
  for every caller, and only what goes out is filtered. A ref landed on the
  default ref only as a squash is held only once `squash-held-complete-v1`
  is set; until `leep-server index-squash-holds` has run (OPERATIONS.md),
  such a ref is left out while the default ref's file is the ref's, and
  named again once the default ref changes that file afterwards.
- **Never left out silently.** Refs are checked, past `limit` too, until
  500 ms after the answer began, like `GET /v1/refs/{name}/overlaps`, so a
  landed ref past the limit is found held and drops out. `more` counts the
  open refs past `limit`, the refs not reached in time and the refs whose
  check failed; none is named unchecked. A ref whose paths were cut at
  2,000 may hide files at or below `p` when its last kept path sorts before
  the last possible one there (`p` followed by `0`, the character after
  `/`); it is counted in `cut` and its entry marked `cut`, whether it is
  named, its kept files there are all as on the default ref, or it has
  none there, but not when the default ref holds it. `cut` is apart from
  `pending`, since asking again does not change it. Refs past the 14 days,
  or not yet worked out, are not counted there; the second shows as
  `pending`.
- **Cached by the heads.** Each answer per (path, ref head, default ref
  head) is kept once every file was compared and while it holds at most 64
  files, at most 4,096 answers, all dropped past that; a held ref's answer
  stays until it moves.
- It counts against the `log_filtered` read class, and the server lists
  `review-refs` in its features. The caller is not told apart: the CLI
  marks the working copy's own ref `(this ref)` and a ref last moved by
  its own principal, and hides nothing. While the answer is `pending` the
  CLI asks once more within its 2 s and then says so. An older server, an
  error or no answer in 2 s leaves `leep who` as it was.
