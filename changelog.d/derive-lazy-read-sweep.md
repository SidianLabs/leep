### A sweep that finds reads of lazily created trees outside their scope
- **Tests.** `scripts/lazy-read-sweep.sh` runs the leep-derive and
  leep-server tests with every create lazy and the caches emptied before
  every store read (`LEEP_TEST_LAZY_CREATE=1`,
  `LEEP_TEST_FORGET_LAZY_TREES=log`), records each read site that then finds
  nothing, and fails on a failed test or on a site
  `scripts/lazy-read-sweep/allow.txt` does not allow by the exact frame
  that reads. The tests that assume stored trees run in a second pass
  (`eager.txt`); `skip.txt` names what does not run and why. It is not a
  required check yet (docs/OPERATIONS.md, "Crash and fault tests").
- **Tests.** The gc tests' dangling check counted the tree nodes of a
  lazily created tree, which are never stored, as dangling objects. It now
  accepts an unstored node only if it reads, and asks that a repository
  with cold caches list every file of every changeset with its content
  stored.
