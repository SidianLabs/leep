### A land and an abort say what happened
- **Fixed.** After `leep land --squash` that the server rebased, the note
  says that the landed files are not those your checks ran on only when the
  landed tree differs from the review ref's. A rebase onto changes the review
  ref already holds, such as a lower ref of a stack landed first, now says
  that the files are the checked ones. `leep_land_squash` in `leep-mcp` says
  the same and adds `same_files`.
- **Fixed.** `leep merge --abort`, `cherry-pick --abort` and `revert --abort`
  call discarded, and keep in `leep saved`, only what you wrote after the
  operation. The operation's own conflict markers and files are put back
  without a copy and named on a line of their own (`undone_paths` in
  `--json`). A stop recorded by an older leep keeps and names every path, as
  before.
- **Fixed.** `leep status` during a merge of `main`'s head no longer advises
  `leep merge main`; during another merge it says that merge comes after
  `leep commit` ends the one in progress.
