# 0147. Conflicts name where a deleted file went
Status: Accepted (step 1 built; step 2: the follow and `resolve --into` built)
Date: 2026-12-26

## Context
Every merge is the server's: `POST /v1/merge`, `POST /v1/rebase` and a
land's own replay all run the tree merge in `leep-derive` (`merge.rs`),
which matches files by path. When one side moved a file and the other
changed it at its old path, the merge sees a delete against a change. It
answered a conflict with no text merge, the client kept one side's
version at the old path, and `leep resolve PATH` took whatever the disk
held. In a merge into the side that moved the file, that is no file: the
change was dropped without anyone choosing it. The other way round, the
change stayed at the old path beside the moved copy, so the tree held a
stale duplicate. Agents that resolve every listed path did this without
seeing it. Rename detection (`leep_core::rename`) existed, but only for
`leep diff --renames` and status.

## Decision
Step 1 (built):
- A conflict where one side deleted the path and the other changed it
  names where the deleting side moved the file: `Conflict::renamed`
  (`to`, `similarity`, `exact`, and `also`, how many other files that side
  added with the same content and kind, counted once per content and
  kind; `to` is the first in path order).
  The server finds it with the detection `GET /v1/diff?renames` uses, on
  the diff from the merge base to the deleting side, so the conflict and
  `leep diff --renames` always agree. With several merge bases (ADR 0071)
  it uses the first, the one the tree merge runs against; a rename made
  relative to another base may then go unnamed. Only the name is
  affected.
- The search runs once per answer, only when such a conflict exists, for
  every such path at once (a folder moved against edits in it costs one
  search per deleting side). A land runs it after it has decided to answer
  a conflict, not per replay attempt, and outside its land slot and any
  database connection; the land's latency metric leaves it out, and the
  search records its own time. A budget of 500 ms covers it, reads
  included, but cuts only at await points: the pairing and fingerprint
  steps are synchronous and, once started, finish within the rename
  limits. A search that fails or runs out answers the conflict without a
  name and sets `rename_unsearched`, never an error. `POST /v1/land/check` names
  them the same way, since its answer must be the land's. The target, and
  each file `also` counts, is checked with the caller's read access like
  any path in the answer.
- The server still refuses and names the file; it does not move the
  change. CLAUDE.md forbids resolving conflicts silently on the server,
  and a change written at a path it was not made at would be judged, and
  carry verdicts (ADR 0089), under paths whose owners never saw it.
- The client says it on the conflict line ("renamed to b.txt on your
  side; main (landed) changed it, and that change is not in b.txt") for
  merge, land, sync, rebase, restack, cherry-pick and stash, names both
  sides with the operation's labels, and keeps the field in
  `.leep/state.json` (`sides.deleted`, [FORMATS](../FORMATS.md)).
- `leep resolve PATH` without a side refuses for such a conflict while the
  disk at the path still holds what the operation left there (the kept
  version, or no file), with any server, named target or not: detection
  misses renames below the threshold, over its limits, and binaries. What
  the person wrote there, deleted or brought back since is their choice
  and goes through as before. A refusal marks none of the paths named in
  that call and says so. `--ours` and `--theirs` work as before;
  `--force`, which speaks of markers, does not get past it.
- `leep_resolve_and_land` (MCP) accepts any path besides the conflicting
  ones, as before, so a named target needs no change there. The report
  carries `renamed`, and the guidance says the change belongs in
  `renamed.to`, that the old path is resolved in the same call (normally
  deleted), and that a resolution replaces the whole file. A delete of a
  conflicting path the ref no longer has is left out. When that leaves
  nothing to land (every resolution was such a delete and no clean change
  remains), nothing lands and the answer is `unchanged`; any other
  resolution lands, even one whose content equals the ref's.
- A working copy whose conflict an older leep recorded has no
  `sides.deleted`, and plain resolve works as before there; an older leep
  ignores the field.

Step 2, the follow (built): the client follows the rename, in
`overlay::plan_conflicts`, which every client stop goes through (merge,
cherry-pick, revert, land, restack, sync, stash). A conflict is followed
only where nothing else could have been meant:
- `renamed` is exact, the search finished, and `also` is 0: with another
  file of the same content, `to` is only the first in path order, and the
  change could go into the wrong file unseen;
- the base content is not empty: two empty files (an `__init__.py`) are
  equal without being one file;
- no other conflict of the answer names the same `to` or is at it (on a
  disk that ignores case, names that differ only in case count as the
  same, so a follow to `b.txt` does not meet a conflict at `B.txt` in one
  file), and `to` is in the sparse prefixes;
- what the plan writes at `to` still holds the base's content, checked on
  the client.
The move's file then is the base, so the three-way merge of the file is
the changing side's file, binary or not: it is written at `to` and the
old path is removed; a kind changed on one side is kept, on both sides it
is not followed. A followed path is no longer a conflict: it is named on
its own line (`F a.txt -> b.txt`) and in `followed` in `--json`. When every
conflict of a stop was followed, an operation that waits for a commit
(merge, cherry-pick, revert, land, restack) still exits 5 with
`conflicted_count` 0; its first line says what happened ("Merged X without
conflicts left: 1 file followed to where it was moved", "Not landed yet:
..., to check first") rather than "Cannot ... 0 conflicting", and it says
to check the new path, then commit; `sync`
and `stash apply` end with exit 0, and `stash pop` keeps the stash, since
the change went to another file than the one it was stashed from. The
result is the user's own commit, judged by the land policy on its real
paths. The writes go through the same journal and guards as every other
write of the stop, so an abort undoes a follow, and a file in the way at
`to` stops the command. A rename only in case on a disk that ignores case
is one file there, and the overlay writes it as it writes any such rename.
Every other match is named as in step 1, not followed.

Step 2, `leep resolve --into TARGET PATH` (built): for one recorded
delete-against-change conflict (`sides.deleted`), and a TARGET that is
another file on disk, in scope, not itself conflicted, and not PATH under
another spelling on a disk that ignores case. It merges three versions:
PATH's base (`sides.deleted.base`, recorded from the conflict's `base`),
TARGET as it is on disk, and the changed side's file (PATH as it is on
disk when something is there, an edit of it included, else the recorded
side, fetched by hash):
- TARGET holds the base: TARGET becomes the changed file (`taken`);
- the change is the base: TARGET stays (`clean`, nothing written);
- otherwise, when all three are text: `leep_core::text_merge::merge`,
  clean (`clean`) or with markers labelled as the conflict's sides
  (`markers`), TARGET then recorded as an ordinary text conflict whose
  sides (TARGET for the moving side, the change for the other) are kept
  when both can be fetched again, so `--ours`/`--theirs` work there too;
- otherwise (binary, a link, or a merge over `MAX_FILE_STEPS`) it
  refuses and names the hand way; nothing is written.
The kind merges as the follow merges it: TARGET's kind where the change
kept the base's, the change's where TARGET kept it, the one kind where
both changed it alike; two different changes are refused. Markers exit 5
(`conflicted_count` in `--json`).
Blobs are fetched and both files read before a copy of what TARGET and
PATH held is kept (ADR 0146); the copy's hashes (or the disk, for a file
too large to copy) must equal what was read, else nothing is written.
Each path is looked at again before its write. TARGET with markers is
recorded as a conflict before they are written; PATH is removed last,
and a failure there says that TARGET was written and how to finish (delete
PATH, then take the deleting side). Then PATH is marked resolved.
`merge --abort` afterwards puts back a TARGET the merge wrote or recorded
as a conflict; a TARGET only the person's side changed, merged cleanly,
is kept as their edit, its old content in the copy `--into` kept. A conflict recorded without the base is refused with the hand
way. `--json`: `{resolved: [PATH], into, merged, removed, saved?}`. The
conflict line of a rename that was named but not followed gives the
command (`leep resolve --into b.txt a.txt` merges it there) where it can
work (the base recorded, the new path in scope and not conflicted), and the plain
resolve's refusal names `--into` in its hint.

Two sides renaming one file to different names (merged today as two
copies) gets its own ADR.

## Consequences
- An unchanged move against a change needs no one's choice: the change
  lands where the file is now, and the commit records it there.
- A plain `leep resolve` on every listed path no longer drops a change in
  silence; scripts get exit 5 and a message naming the choices instead.
- Clean merges and lands do not run the search. A conflict of this kind
  costs one tree diff and the detection, within the budget.
- `/v1` only gains fields and the `conflict-renames` feature. An old
  client ignores them; a new client against an old server shows the
  conflict without a name and still refuses the plain resolve.
