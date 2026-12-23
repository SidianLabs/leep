### Branches stacked on a squashed branch
- **Docs.** CLI.md and OPERATIONS.md say what to do with a branch started
  on a review ref that has since landed as a squash: start a new ref from
  the target and cherry-pick the branch's own commits, unless the server
  counts what the squash holds, since a merge would otherwise drop a
  commit that undoes part of the squashed branch. OPERATIONS.md's
  migration step 6 now says that only `leep merge` counts squashes.
