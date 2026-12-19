### Blob GC stores no root_tree row
- **Changed.** The blob GC mark computes the root of a changeset that has
  no `root_tree` row for that run only: the mark stores no `root_tree` row
  for the changesets it computes; deriving a lazily created node may still
  store a missing row of the node's holder, as elsewhere (ADR 0069). A
  root computed from a bad read can no longer become a stored row that
  later runs, `land` and readers trust.
- **Added.** The gc report counts the roots the mark computed
  (`root trees computed`); above 1,000 in one run it warns and names
  `leep-server repair rederive --kind root_tree --missing`.
- **Added.** `leep_tree_noop_modifies_total` counts `Modify` changes that
  set a file to the entry its parent's tree already held, once, when a
  client's changeset is created or its root first derived. They are not
  refused.
