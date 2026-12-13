### A `--no-check` backup no longer reports a failed run
- **Fixed.** `leep-server backup --no-check --metrics-file F` wrote
  `leep_backup_last_run_ok 0` although the snapshot sealed, so a nightly
  `--no-check` job fired LeepBackupCheckFailed every night. A run is now ok
  when it sealed and its check, if it ran, found nothing; a skipped check
  also advances `leep_backup_last_success_timestamp_seconds`.
- **Added.** `leep_backup_last_run_checked` (1 when the closure check ran, 0
  for `--no-check`). To require the check, add
  `or leep_backup_last_run_checked == 0` to LeepBackupCheckFailed.
- **Added.** `leep_backup_last_checked_success_timestamp_seconds`, the last
  backup whose check ran and passed: the newest snapshot `restore` accepts
  without `--accept-failed-check`. If all your backups use `--no-check`,
  point LeepBackupStale at it.
