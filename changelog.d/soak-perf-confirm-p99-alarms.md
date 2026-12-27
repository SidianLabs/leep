### The perf job measures a p99 alarm again before it fails
- **Changed.** When the only checks the ratio bench fails are p99s, it runs
  one more base and one more changed run, and an alarmed check fails only
  if every changed run, the third included, is above 1.5 times the slowest
  base run. An alarm the third pair does not confirm passes, marked as such
  in the table and with a warning annotation naming the check. Limits are
  unchanged; a failed count or work check still fails at once, and a job
  runs at most one extra pair (about 80 s). A real slowdown whose third
  changed run happens to be quick now passes; ADR 0081 says how often that
  is estimated to happen.
