### `leep checks ref` shows the head's results

- **Changed.** `leep checks ref` now also prints the head's own check
  results (`head:` and one line per check, or `head: no check results`).
  A ref without a checks policy, such as a review ref CI runs on, has no
  green and is never red, so before this its output never said whether CI
  had passed or failed. `--json` output and exit codes are unchanged.
