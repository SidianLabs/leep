### The unreachable-changeset report stores nothing
- **Fixed.** `leep-server gc --unreachable` (the report) runs on a dry-run
  handle: a tree created without its nodes (ADR 0069) whose chain lost a
  `root_tree` row is derived in memory, with that row, and nothing is
  stored. Before, the derivation tried to store the row, which the report's
  read-only metadata connection refuses, and could store tree nodes in the
  blob store.
