### Maintenance reads unstored trees under their changesets
- **Fixed.** Garbage collection's mark, repacking, retention's content
  liveness and search backfill, and `gc-unreachable`'s report could fail
  with "not found: tree" for a changeset that exists, once the server's
  caches had dropped what built a tree created without its nodes
  (`--lazy-create-trees`). Each now reads under the changesets it walks.
  Verify and `repair rederive`, whose trigram rows and git tree ids are
  keyed by a tree rather than a changeset, read under none and count a row
  whose node they cannot reach as skipped; verify's report also gives the
  number per kind (`unreachable`).
- **Fixed.** Garbage collection's walk of a recently deleted changeset's
  tree, kept until the backup fence passes, stopped at the first node it
  could not find and left the rest of the tree unmarked. It now skips that
  node and marks the rest. The gc report counts such nodes
  (`kept_tree_nodes_missing`; `leep-server gc` prints a line when it is
  above zero) and logs a warning, since blobs only they reach are not
  marked.
- **Tests.** A test for each of gc's mark, the repack walk, content
  liveness, a retention pass and the unreachable report, through a handle
  that did not make the commits, with its caches emptied before every
  read and unscoped reads refused. A backup taken while gc runs, of a
  history with lazy trees, restores every file of every changeset. A
  deleted changeset's kept tree with one node gone still has that node's
  sibling marked.
