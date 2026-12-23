### Restacking a branch after its lower ref landed as a squash
- **Added.** `leep restack` copies a stacked branch's own commits onto the
  target (default `main`) as a new ref (`BRANCH-2`, or `--as NAME`) and
  moves the working copy there; the branch stays as it is. It finds where
  the target's squash of the lower ref ends by the server's squash rows or
  an equal tree, or by `--after ID`, and always says which commits it takes
  as already there. Merges of the target or of the lower ref are left out;
  any other merge stops it before anything is copied. A conflict stops it
  like a cherry-pick: `--continue` (which also takes a resolution you
  committed, and refuses changes outside the conflicting commit's paths)
  and `--abort` (which throws away only what the restack wrote, refuses
  before writing anything that would overwrite your own work, and names
  the commits made while stopped). No ref is made
  until the last copy, and other commands that move the base or land refuse
  meanwhile. `--dry-run` prints the plan.
- **Changed.** When `leep merge` or `leep land --squash` stops because a
  merge against the old base would lose a branch's own change, the way out
  it prints is now one `leep restack` instead of a new ref and a list of
  cherry-picks.
- **Docs.** CLI.md, "Restacking a branch".
