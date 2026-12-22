### Conflict lists keep every file name on its own line
- **Changed.** Several outputs now print file names with control characters
  and Unicode direction and line-separator controls escaped, as `log`,
  `show` and `status` do:
  - the conflicted files that `land`, `sync`, `merge`, `cherry-pick`,
    `revert`, `rebase` and `stash pop` list;
  - the files land messages name (uncommitted changes not landed,
    conflicts while files are uncommitted, what a server's copy also
    changes, paths outside a sparse checkout);
  - the paths a land refused for review still waits on, whose columns
    line up on the escaped names.
  Where a name prints escaped, the hints show `PATH` in the `leep cat` and
  `leep restore` commands and say that `leep --json status` names it.
  `--json` is unchanged.
