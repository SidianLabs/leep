### The changeset sweep's two cron jobs report apart
- **Fixed.** The documented crontab ran the sweep's condemn and collect
  under one wrapper name, so a condemn that succeeded every night kept
  `LeepUnreachableGcStale` quiet while the collect failed. The jobs are now
  `gc_unreachable_condemn` and `gc_unreachable_collect`, and the rule fires
  when either has not succeeded in 3 days, reading the old name only where
  the collect's series is missing. Change the crontab as `docs/OPERATIONS.md`
  ("Changeset garbage collection") says, then delete the old
  `leep_gc_unreachable.prom`.
