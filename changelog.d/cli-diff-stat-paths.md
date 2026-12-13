### Diff stat and path filters
- **Added.** `leep diff --stat` prints git's `--stat` summary (per-file
  counts and a `+`/`-` graph, `Bin A -> B bytes`, `{old => new}` renames,
  and the `N files changed` total) instead of the patch, for the working
  copy, `REV` and `FROM TO`; `--json --stat` prints the counts.
- **Added.** `leep diff [REV] -- PATH...` and `--path PATH` limit the diff
  to files or directories, relative to the current directory. One path
  narrows the server's diff to it. `leep review show` takes the same
  filter for its paths, stat and `--diff`.
- **Changed.** `leep restore` and the new filters resolve `..` in a path
  (`../docs` from `crates/`), and refuse one that climbs above the
  working copy, instead of rejecting every `..`.
- **Changed.** `leep review show`'s per-file counts come from the same line
  diff as the patch rather than from parsing it, so an added line that
  starts with `++ ` is counted; `--json` adds `bytes` for a binary file.
