### Clearer words after a squash, on a review ref and after a restore
- **CLI.** `leep branch -d` deletes a branch the target holds as a squash
  of its tip, when the server counts squashes and nothing reverted the
  squash since, and names the squash; whenever that is not certain it keeps
  the branch and says why. Only reverts that carry the revert mark are
  looked for, not later commits that change the same files, and once the
  branch is gone garbage collection can remove its own commits. `leep review status` on a changeset its ref
  already holds no longer lists what each path would need, and without
  `--ref` on a ref other than `main` a note gives the command for `main`.
  `leep restore` of deleted files says that only their committed content
  came back.
