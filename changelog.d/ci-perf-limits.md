### The perf job fails less on noise and more on extra work
- **Changed.** The ratio bench runs a warm-up of the base first and shows
  its readings without judging them. A p99 check now fails only when both
  B runs are above 1.5 times the slower A run. The two pool peaks are shown
  and not judged. Statements per land must stay within 1.15x (land pool
  1.3x), write bytes within 1.1x and database bytes within 1.15x. A failed
  work-per-land check says what to do when a change adds the work on
  purpose. A reading missing from some runs, or from B, now fails instead
  of being skipped, and the bench stops when a server dies during a run.
  On the last 46 attempts on `main`, none of which held a real slowdown,
  the new rules fail 1 and the old ones failed 4. A simulated 2x slowdown
  of B still fails some p99 check in 35 of them, and 3x in 44. The job
  takes about 40 s longer.
