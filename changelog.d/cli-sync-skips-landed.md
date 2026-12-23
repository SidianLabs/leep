### Sync and rebase leave out commits already landed
- **Fixed.** `leep sync` and `leep rebase` replayed a local commit that had
  already landed (a land whose working copy could not move to the server's
  copy leaves the working copy on it), as an empty copy that the next
  `leep land` added to the target a second time. They now ask the server
  (`POST /v1/landed-copies`, feature `landed-copies`) and leave such
  commits out, and also any whose replay comes out empty; each is printed,
  and listed in `--json` as `skipped`. A commit whose copy landed is left
  out even if the target reverted that copy since (replaying it would undo
  the revert); its change is then not on the target, and the line names
  the revert and the `leep revert` that brings the change back. Older
  servers are not asked; a server that fails to answer stops the sync
  before anything changes (ADR 0135).
- **Tests.** The soak counts lands whose working copy could not follow
  (`cli_land_working_copy_not_moved`), and when a CLI agent's change is
  missing or doubled in a ref's history, the report and summary carry
  that agent's commands and output around it (`cli_output`).
