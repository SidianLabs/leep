# 0147. Conflicts name where a deleted file went
Status: Accepted (step 1 built; step 2 decided, not built)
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
  added with the same content and kind; `to` is the first in path order).
  The server finds it with the detection `GET /v1/diff?renames` uses, on
  the diff from the merge base to the deleting side, so the conflict and
  `leep diff --renames` always agree.
- The search runs once per answer, only when such a conflict exists, for
  every such path at once (a folder moved against edits in it costs one
  search per deleting side). A land runs it after it has decided to answer
  a conflict, not per replay attempt, and outside its land slot and any
  database connection. One budget covers all of it, reads included; a
  search that fails or runs out answers the conflict without a name and
  sets `rename_unsearched`, never an error. `POST /v1/land/check` names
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
  that call and says so. `--ours` and `--theirs` work as before.
- `leep_resolve_and_land` (MCP) accepts a resolution at a named target as
  well as at the conflicting paths, and nothing else.
- A working copy whose conflict an older leep recorded has no
  `sides.deleted`, and plain resolve works as before there; an older leep
  ignores the field.

Step 2 (decided, not built): the client follows the rename. In
`overlay::plan_conflicts`, for a conflict with an exact or kind-only
`renamed`, it merges the base, the target and the changed text with
`leep_core::text_merge`, writes the result at the target and removes the
old path; markers make it an ordinary text conflict there. A similar
match is named but not followed without `leep resolve --into TARGET
PATH`. The result is the user's own commit, judged by the land policy on
its real paths. Where `also` is not zero, the follow says that other files
match as well.

Two sides renaming one file to different names (merged today as two
copies) gets its own ADR.

## Consequences
- A plain `leep resolve` on every listed path no longer drops a change in
  silence; scripts get exit 5 and a message naming the choices instead.
- Clean merges and lands do not run the search. A conflict of this kind
  costs one tree diff and the detection, within the budget.
- `/v1` only gains fields and the `conflict-renames` feature. An old
  client ignores them; a new client against an old server shows the
  conflict without a name and still refuses the plain resolve.
