### Maintenance reads unstored trees under their changesets
- **Fixed.** Garbage collection's mark, repacking, retention's content
  liveness and search backfill, and `gc-unreachable`'s report could fail
  with "not found: tree" for a changeset that exists, once the server's
  caches had dropped what built a tree created without its nodes
  (`--lazy-create-trees`). Each now reads under the changesets it walks.
  Verify and `repair rederive`, whose trigram rows and git tree ids are
  keyed by a tree rather than a changeset, read under none and report a
  node they cannot reach as recoverable.
- **Tests.** A test for each of gc's mark, the repack walk, content
  liveness, a retention pass and the unreachable report, through a handle
  that did not make the commits, with its caches emptied before every
  read and unscoped reads refused. A backup taken while gc runs, of a
  history with lazy trees, restores every file of every changeset.
