### A land and an abort say what happened
- **Fixed.** After `leep land --squash` that the server rebased, the note
  says whether the landed files are the same as those of the head of the
  branch that was squashed. A rebase onto changes the branch already holds,
  such as a lower ref of a stack landed first, now says they are the same
  and no longer asks for the checks again. The note names `--exact` only
  when it was not given. `leep_land_squash` in `leep-mcp` says the same and
  adds `same_files`.
- **Fixed.** `leep merge --abort`, `cherry-pick --abort` and `revert --abort`
  call discarded, and keep in `leep saved`, only what you wrote after the
  operation. The operation's own conflict markers and files are put back
  without a copy and named on a line of their own (`undone_paths` in
  `--json`). For scripts that count them: `discarded` and `discarded_paths`
  in `--json` now hold only the paths you changed, no longer every path put
  back. A stop recorded by an older leep keeps and names every path, as
  before.
- **Fixed.** `leep status` during a merge of `main`'s head no longer advises
  `leep merge main`; during another merge it says that merge comes after
  `leep commit` ends the one in progress.
