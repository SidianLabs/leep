### The changeset sweep's two cron jobs report apart
- **Fixed.** The documented crontab ran the sweep's condemn and collect
  under one wrapper name, so a condemn that succeeded every night kept
  `LeepUnreachableGcStale` quiet while the collect failed. The jobs are now
  `gc_unreachable_condemn` and `gc_unreachable_collect`, and the rule fires
  when either has not succeeded in 3 days, reading the old name only where
  the collect's series is missing; a job that has run and never succeeded
  fires too. A server is not protected until its crontab is changed as
  `docs/OPERATIONS.md` ("Changeset garbage collection") says; once the new
  collect has succeeded, delete the old `leep_gc_unreachable.prom` from the
  wrapper's text-file directory (`LEEP_TEXTFILE_DIR`).
