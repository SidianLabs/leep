### The soak judges memory growth at its floor
- **Changed.** `leep-soak` judges the growth per hour of the server's
  memory outside its caches (`--max-held-mib-h`), and of that without the
  segment indexes (`--max-held-rest-mib-h`), at their floor: the smallest
  value in each full 10-minute window of the second half, and the
  steepest line fitted through those floors from any window on, over at
  least three windows. Passes and repacks that fall late in a run no
  longer decide the result, and a leak that starts late shows at its full
  rate. The limits are unchanged. The report names the minute the judged
  fit starts at, and keeps the fit through every window's floor and the
  slope over all samples as information.
- **Docs.** `docs/OPERATIONS.md`, "Soak tests": how the floor is read, that
  a leak starting in the last 30 minutes of a run can be missed, and that
  the weekly CI run is too short for these figures to be judged.
- **Tests.** Made-up samples with seeded peaks: peaks alone and a leak of
  half the limit pass; a leak above the limit fails from the start and
  from two thirds of the run on; only full windows count.
