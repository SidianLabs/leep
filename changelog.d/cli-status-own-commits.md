### Status counts the branch's own commits
- **Added.** `leep status` says how many of the commits ahead are the
  branch's own, `base is 38 commits ahead of review/x (3 of its own)`, and
  `--json` has them in `ahead_own`: the commits on the base's first-parent
  chain that neither the target nor `main` holds, so a merge of `main` or of
  another branch counts once, and commits a squash landed do not count. It
  reads one small page of the base's log (and at most one more, sized to
  what the walk needs), each asked once and for at most 2 seconds, and
  falls back to `(N not on main)` when that cannot say. A target the server does not have
  yet gets the count against `main` alone. `ahead_not_on_main` is unchanged.
