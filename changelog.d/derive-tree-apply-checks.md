### Blob GC stores no root_tree row
- **Changed.** The blob GC mark computes the root of a changeset that has
  no `root_tree` row in memory, for that run only, and stores no row. A
  root computed from a bad read can no longer become a stored row that
  later runs, `land` and readers trust.
- **Added.** `leep_tree_noop_modifies_total` counts `Modify` changes that
  set a file to the entry its parent's tree already held. They are not
  refused.
