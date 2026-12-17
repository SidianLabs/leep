### `leep status` separates your commits from `main`'s
- **Changed.** On a branch, `leep status` says how many of the commits ahead
  are not on `main`: after a rebase, `11 commits ahead (1 not on main)`.
  `--json` has the count in `ahead_not_on_main`.
