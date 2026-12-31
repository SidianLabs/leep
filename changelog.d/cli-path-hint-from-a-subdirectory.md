### A path typed from a subdirectory is named from the root
- **Changed.** `leep log --path` and `--follow`, `leep provenance --path`
  and `leep last-change` still read a path from the repository's root. When
  one finds nothing and names a file or directory from the current
  directory, the note (log, provenance) or the hint (last-change) now gives
  that path from the root as the argument to give instead (`--path=PATH`,
  `--follow=PATH`, or the path alone for last-change), so the revision and
  filters already given still apply.
