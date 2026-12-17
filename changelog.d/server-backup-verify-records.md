### `restore` accepts a snapshot that `backup-verify` passed
- **Changed.** `leep-server backup-verify` records a pass beside the snapshot
  (`verified.json`), and `restore` from the same blobs then accepts a snapshot
  whose own check was skipped (`backup --no-check`) or failed. Before, it took
  `--accept-failed-check` however often `backup-verify` had passed. Each
  `backup-verify` withdraws the earlier record before it checks, and fails if
  it cannot. A restore that only the record allows refuses `--no-check`, since
  a blob may have been lost since.
- **Changed.** `backup-verify` without `--rehash` says that it did not read the
  blobs' bytes.
- **Changed.** The refusal names the ways on: `backup-verify`, an earlier
  snapshot, or `--accept-failed-check`.
- **Docs.** docs/OPERATIONS.md says, beside the nightly example, what
  `--no-check` means for `restore`.
