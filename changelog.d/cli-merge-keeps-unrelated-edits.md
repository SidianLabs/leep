### `leep merge`, `cherry-pick` and `revert` keep changes they do not touch
- **Changed.** `leep merge`, `leep cherry-pick` and `leep revert` go on
  when no uncommitted change is on a path they write or remove, and keep
  those changes as they are; stderr names them (`kept_aside` in `--json`).
  They refused every uncommitted change before. A change on a path they
  write, or something in the way of one, still stops them before they
  write anything, and is now named. The commit that ends a stopped merge,
  cherry-pick or revert leaves those changes out and names them
  (`left_out_paths`); they stay uncommitted. `leep status` names them while
  the operation is open (`kept_aside`). A leep older than this one that
  ends such an operation commits them.
