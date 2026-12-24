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
  meanwhile, as do `merge`, `cherry-pick` and `revert --abort`; after a kill
  while it wrote files, every refusal names `leep restack --abort`.
  `--dry-run` prints the plan.
- **Fixed.** A file or folder in the way of `leep merge`, `cherry-pick`,
  `revert`, `restack`, `sync` or `apply` is named with the way past it
  (move it out of the folder) instead of no hint or `--force`, which they
  do not have.
- **Changed.** The commit that ends a stopped `merge`, `cherry-pick`,
  `revert` or `restack` names any file it takes in that an ignore rule
  matches (one line on stderr, and `ignored_paths` with `--json`) instead
  of taking it in without a word.
- **Fixed.** `leep merge`, `cherry-pick`, `revert` and `restack --abort`
  tell a file by its mode as well as its content, so a `chmod` is an edit
  like any other: it is no longer taken as what the operation wrote, or
  recorded as the branch's without a word.
- **Changed.** When `leep merge` or `leep land --squash` stops because a
  merge against the old base would lose a branch's own change, the way out
  it prints is now one `leep restack` instead of a new ref and a list of
  cherry-picks.
- **Docs.** CLI.md, "Restacking a branch".
