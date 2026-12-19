### The changeset sweep's mark stores no derived row
- **Fixed.** `gc --unreachable`'s mark derived and stored a changeset's
  `generation` row when it was missing (as after the compactor retired
  it), from what the sweep read. A damaged read there left a wrong row
  that every later ancestry answer used, and a wrong generation could
  narrow the scan window. The mark now finds the window by parent hops,
  as a land's check walks, reads no generation and writes no derived row.
  It walks heads and attestation names in order, so a fault test's seed
  fixes its run. The `gc --unreachable` report may still store a
  `root_tree` row it builds a tree node from; that is to follow.
