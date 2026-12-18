### `leep reset --hard` asks which revision
- **Changed.** `leep reset --hard` with no revision used to go to the base's
  first parent, undoing the last commit as well as discarding uncommitted
  changes, where `git reset --hard` keeps the commit. It now refuses, changes
  nothing, and prints the two commands the caller may mean, with their ids:
  `leep reset --hard <base>` to discard only the uncommitted changes, and
  `leep reset --hard <parent>` to undo the last commit too (the parent only
  when there is one, and `--force` in both when there are uncommitted
  changes). `leep reset` without `--hard` still defaults to the parent and
  keeps the files.
