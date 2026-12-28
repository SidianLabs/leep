### Large diffs print faster
- **Fixed.** `leep diff`, `leep show -p` and `leep review show --diff` build the
  patch of a change of 1 MiB or more of file content on up to 8 cores, a file on
  each; a single large file is not faster. The git ids on the `index` lines had
  made large diffs slower.
- **Fixed.** `leep diff --functions` no longer fails where the system refuses it
  another thread.
