### The repack walk reports every cut, and hints only readable bases
- **Fixed.** A first parent's tree node the repack walk could not read
  (or found missing) was still named as the delta base of the child's
  node, so a consolidation measuring its gain failed on the same read. It
  is no longer hinted; the node takes the last node at its path instead.
  A missing parent node now also marks the walk as cut short.
- **Changed.** A walk stopped by `walk_limit` with history left says so
  (`PackOrder::limited`). Consolidation still remembers its figure, as a
  walk again from the same refs takes the same changesets, and logs once
  per largest pack that frames past the limit wait for
  `leep-server repack --full`.
- **Added.** The automatic delta repack logs a walk cut short (by
  damage, the cap on derived nodes, or the limit) and counts it in
  `leep_repack_auto_walks_truncated_total` (consolidation in
  `leep_repack_consolidate_walks_truncated_total`); `leep-server repack`
  prints it, and its `--json` report has `walk_truncated`.
