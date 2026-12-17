### A passed `backup-verify` makes a snapshot restorable
- **Changed.** `leep-server backup-verify` records a pass beside the snapshot
  (`verified.json`), and `restore` from the same blobs then accepts a snapshot
  whose own check was skipped (`backup --no-check`) or failed. Before, it took
  `--accept-failed-check` however often `backup-verify` had passed. A later
  failure withdraws the record.
- **Changed.** The refusal names the ways on: `backup-verify`, an earlier
  snapshot, or `--accept-failed-check`.
- **Docs.** docs/OPERATIONS.md says, beside the nightly example, what
  `--no-check` means for `restore`.
