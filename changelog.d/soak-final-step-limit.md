### The soak's final-step limit follows the changeset count
- **Changed.** Without `--final-step-timeout`, `leep-soak` counts the
  changesets in the store when the swarm stops and gives each final step
  four times the expected time of `verify --full --rehash` over them
  (22.75 ms a changeset plus 0.377 ms for each 1,000 in the store,
  measured), at least 10 minutes; 20 minutes when
  the store cannot be counted. A long soak no longer fails on time alone,
  and a verify that hangs or becomes four times slower still fails. An
  explicit `--final-step-timeout` still wins. The log names the count and
  each step's limit before the final steps and as each starts, and the
  report and summary have the count, the limit and what each step took.
  The Soak workflow no longer passes the flag.
- **Changed.** A run stopped early by a violation says so, with the
  second and the violation, before the final steps, and the report has
  it under `stopped_early`.
