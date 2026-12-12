### The repack walk reports every cut, and hints only readable bases
- **Fixed.** A first parent's tree node the repack walk could not read
  was still named as the delta base of the child's node, so a
  consolidation measuring its gain failed on the same read. It is no
  longer hinted.
- **Fixed.** A walk stopped by `walk_limit` with history left to walk now
  says it was cut short, like one stopped by an unreadable tree, so the
  consolidation no longer remembers its figure for the largest pack.
- **Added.** The automatic delta repack logs a walk cut short and counts
  it in `leep_repack_auto_walks_truncated_total` (consolidation in
  `leep_repack_consolidate_walks_truncated_total`); `leep-server repack`
  prints it, and its `--json` report has `walk_truncated`.
