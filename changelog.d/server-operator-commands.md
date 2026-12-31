### Operator commands say what went wrong
- **Fixed.** `leep-server backup` checks that `--metrics-file` can be written
  before it starts. If the file still cannot be written afterwards, it says the
  snapshot is sealed and exits 3, not 2, which means nothing was sealed.
- **Fixed.** `leep-server gc --unreachable --metrics-file` no longer writes
  `leep_gc_unreachable_last_run_timestamp_seconds`. The documented cron wrapper
  writes when each job last ran (`leep_gc_unreachable_condemn_last_*` and
  `leep_gc_unreachable_collect_last_*`), and node_exporter logs an error when
  two files carry one metric.
- **Changed.** `leep-server repack` says on stderr that it is waiting before its
  cleanup, for how long, and when the wait may be skipped.
- **Changed.** A `leep-server` subcommand run without `LEEP_META` or
  `LEEP_BLOBS`, where no default store exists, names the missing setting instead
  of a path under `./leep-data`.
