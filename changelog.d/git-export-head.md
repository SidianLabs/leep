### A new export repository's HEAD is the exported branch
- **Fixed.** `leep-git export` into a repository it creates pointed HEAD
  at the machine's `init.defaultBranch` (gix's choice), so with
  `--branch` set to any other name a clone checked nothing out. HEAD now
  names the exported branch, set before anything is written, so an export
  that fails part way leaves HEAD on the branch its rerun makes. A
  repository that already existed keeps its HEAD. A branch name git
  cannot use is refused before the repository is created.
- **Tests.** An export under `trunk` clones onto `trunk` with its files,
  a second export leaves a HEAD the user moved, and a bad name creates no
  repository.
