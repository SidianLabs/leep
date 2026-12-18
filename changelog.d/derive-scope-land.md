### Lands read unstored trees under their batch
- **Fixed.** A land could fail with a 500 or a 404 ("not found: tree")
  for a changeset that exists. This happened when the land moved a ref
  to a changeset created without its tree nodes (`--lazy-create-trees`),
  or replayed a stack of such changesets on the fast path, and the
  server's caches had dropped what built those trees. A land's replay and
  staging now read under the batch's changesets and the head it started
  from. Storing a changeset's unstored tree, which the changeset sweep
  also does, reads under that changeset.
- **Tests.** Tests for a fast-forward, a fast-path replay, a slow replay
  and a batch, through a handle that did not make the commits, with its
  caches emptied before every read and unscoped reads refused. In a test
  build, `LEEP_TEST_LAZY_CREATE=1` makes every handle create trees lazily,
  so `LEEP_TEST_REQUIRE_SCOPE=1` with it sweeps a whole suite. The fault
  tests that waited without end for a step (a swap, a flush, a write) now
  fail after a minute of wall time, naming the step.
