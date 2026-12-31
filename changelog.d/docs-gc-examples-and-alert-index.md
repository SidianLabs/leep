### Operations docs: gc examples that run, and the full alert index
- **Docs.** The `gc --full` example in `docs/OPERATIONS.md` now passes
  `--backups`, without which it is refused. The crontab there runs `gc`
  under `flock` and the `leep-cron` wrapper, as the runbooks do, so
  `LeepGcStale` gets its success time. The `LeepUnreachableGcStale`
  runbook says that a sweep which has never run raises nothing, since it
  is off by default.
  The `--request-timeout` help says `gc` refuses, not warns, when its
  fence does not cover the bounds, unless `--dry-run` or `--unsafe-fence`.
  The runbook alert index has a row for `LeepMirrorLandBranchFailing`.
