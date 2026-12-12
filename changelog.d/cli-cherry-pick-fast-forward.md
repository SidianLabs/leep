### Cherry-pick says when it takes a changeset as is
- **Fixed.** `leep cherry-pick X` on a working copy whose base already is
  X's parent printed `Cherry-picked X as X`, which read as if a copy had
  been made. It now prints `Cherry-picked X as is (fast-forward, same id)`,
  and `--json` output carries `"fast_forward": true` (false for a copy or
  a revert).
