### The soak keeps derived rows past the manifest refresh
- **Tests.** The soak's server keeps rows for two minutes after the segment
  that holds them is live, where its small segment limits deleted them at
  once. Its gc runs in a process of its own and decides a miss against a
  manifest up to a minute old, so it could report live data missing that a
  segment held. `leep-server` gains the hidden testing flag
  `--debug-derived-segments-retire-after`, refused unless
  `--debug-derived-segments-small` or `-quick` is set. The soak asks for
  retired rows only in runs of four minutes or more, and a shorter run's
  summary says retirement was not judged.
