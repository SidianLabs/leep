### A search no longer loses its first parent's unstored tree
- **Fixed.** A search, or the index warmer, of a changeset whose tree is
  stored (a land's rebased copy or a merge) whose first parent was created
  without its tree (`--lazy-create-trees`) could answer "not found: tree"
  for the parent's root once the server's caches had dropped what built
  it. The filters it derives are patched after the parent's tree, and
  that read now names the parent, which can derive it again.
- **Tests.** A search of a rebased copy, a merge and a land batch, and the
  index derivation of a rebased copy, with the caches emptied before each
  tree read. `LEEP_TEST_FORGET_LAZY_TREES=1` empties them before every
  tree read in any test build (feature `test-hooks`), to find reads of a
  tree outside their walk's changesets.
