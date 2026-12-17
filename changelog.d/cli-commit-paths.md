### Commit only some paths
- **Added.** `leep commit PATH... -m MESSAGE` records only the changes to
  those files and directories and leaves the rest of the working copy as it
  is. A path with nothing to commit is refused, and so is splitting a merge,
  a cherry-pick, a revert or a land's conflict resolution.
