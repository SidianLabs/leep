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
- **Fixed.** `leep-perf-compare` skips a check only when the base runs do
  not name its value; a count a swarm could not read (`null`) fails as not
  reported, so a failed scrape cannot hide a regression.
