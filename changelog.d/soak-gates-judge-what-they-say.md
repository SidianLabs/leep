### Soak and swarm gates judge what they say
- **Fixed.** `leep-soak`'s land p99 gate judges every land request the
  client waited for, whatever the answer, as `--max-land-p99` says, where it
  took only those answered 200; `leep land` runs get a row of their own, so
  a CLI-only soak has a land gate too. Each run is timed from its own start,
  and what overlapped a restart is left out and counted; a row with nothing
  to judge says `not judged`.
- **Fixed.** A threshold that was not judged prints `not judged` and has
  `pass: null` in the report, where it printed `ok`; `--max-rss-slope-mib-h`
  set but not judged is a warning.
- **Fixed.** `leep-swarm` reports a counter from the servers' metrics as
  unknown (`-`, `null`) when a metrics page could not be read or none was
  given (`--metrics`), where it counted zeros, and reads the closing page once every agent has
  finished, as the lands it divides by are counted.
- **Fixed.** `leep-swarm` and `leep-land-bench` say in their results
  (`metrics_unread`) when the servers' metrics pages could not be read, and
  `leep-perf-compare` fails such a run, A or B, with a line naming it, so a
  failed scrape is not skipped as a server without the metric.
  `leep-land-bench` reports those counts as unknown too, where it counted a
  page it could not read as zeros.
