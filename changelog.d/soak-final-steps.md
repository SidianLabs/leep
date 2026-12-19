### Soak final steps are bounded and leave evidence
- **Changed.** `leep-soak` writes its report and summary when the swarm
  stops and again after the final steps, bounds each final step with
  `--final-step-timeout` (default 20m; stack dumps and `pg_stat_activity`
  are saved before a step is killed), prints a progress line every minute
  while they run, and saves `evidence-tree-*.json` when an answer names a
  missing tree. The soak workflow's job now fits the hosted runners' six
  hours, with a plan step that shortens a run that would not.
