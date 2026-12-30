### A history repair checks the last merges it reads
- **Changed.** `repair rederive --kind history-tree-v4` (and `verify
  --derived history-tree-v4`) now also recompute and check `last_merge-v1`,
  which a merge's history reads to find its merge base, before the history
  itself, as they already did for `generation`, `skiplist` and
  `root_tree`.
