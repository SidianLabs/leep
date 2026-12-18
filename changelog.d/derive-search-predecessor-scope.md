### A search no longer loses its first parent's unstored tree
- **Fixed.** A search of a just-landed changeset could answer 404 ("not
  found: tree"). This happened when the landed changeset (a land's rebased
  copy, or a merge) had a first parent created without its tree
  (`--lazy-create-trees`), once the server's caches had dropped what built
  that tree. The index warmer's derivation of such a head could fail the
  same way, and so could the retention pass's filter backfill of a head's
  root. The filters a search derives are patched after the parent's tree,
  or after an older ancestor's when the parent has none. Each of those
  reads now names the changeset whose tree it reads, which can derive the
  tree again. The search reads the parent when it does not hold it, takes
  the scope and the predecessor from that one read, and reads every tree
  (the root, a path it starts under) inside the scope. That read is one
  more metadata call for a search in a process that does not hold the
  searched changeset, also when every index row is stored (`search warm`
  in the operation budgets).
- **Not covered.** The backfill's walk below a head's root, and the
  filters it derives for those directories, still read outside any scope;
  that is left for the maintenance reads.
- **Tests.** A search of a rebased copy, a merge and a land batch; a
  search in a fresh process; a search under a path of an unstored tree;
  the index derivation of a rebased copy, and after a stand-in ancestor;
  the warmer and the filter backfill of such a head. Three of them read
  through a handle that did not make the commits, emptying its caches
  before every read of a stored node, and fail without the fix; the others
  empty the caches of the handle that made the commits, which still finds
  the trees it built. `LEEP_TEST_FORGET_LAZY_TREES=1` empties the caches
  before every read from the blob store in any test build (feature
  `test-hooks`).
