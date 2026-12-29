### Blame no longer credits lines to a merged branch's unrelated changesets
- **Fixed.** `leep blame` and `leep log -L` could credit lines to a changeset
  that never touched the file: when a branch that had merged `main` was merged
  back, the walk down `main` could go on down the branch instead.
- **Changed.** Blames cached by earlier versions are not used any more: the
  cache kind is `blame-v3`, and the first blame of each file after the upgrade
  is computed again. `leep-server upgrade-index --drop-retired --old-servers-stopped`, or
  `leep-server repair drop --kind blame-v2`, deletes the old rows once no
  server of an earlier version runs.
