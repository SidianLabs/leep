### A search no longer loses its first parent's unstored tree
- **Fixed.** A search of a just-landed changeset could answer 404 ("not
  found: tree"). This happened when the landed changeset (a land's rebased
  copy, or a merge) had a first parent created without its tree
  (`--lazy-create-trees`), once the server's caches had dropped what built
  that tree. The index warmer and the retention pass's filter backfill
  could fail the same way. The filters a search derives are patched after
  the parent's tree, or after an older ancestor's when the parent has none.
  Each of those reads now names the changeset whose tree it reads, which
  can derive the tree again. The search reads the parent when it does not
  hold it, takes the scope and the predecessor from that one read, and
  reads every tree (the root, a path it starts under) inside the scope.
- **Tests.** A search of a rebased copy, a merge and a land batch; a
  search in a fresh process; a search under a path of an unstored tree;
  the index derivation of a rebased copy, and after a stand-in ancestor;
  the warmer and the filter backfill of such a head. In each, the caches
  are emptied before every tree read. `LEEP_TEST_FORGET_LAZY_TREES=1` empties
  them before every tree read in any test build (feature `test-hooks`), to
  find reads of a tree outside their walk's changesets.
