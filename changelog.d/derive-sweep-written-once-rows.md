### The changeset sweep no longer deletes rows that only a create writes
- **Fixed.** The tombstone pass of `gc --unreachable` no longer removes
  `created-by-v1` and `rebased-origin-v1` rows. They are written with their
  changeset and deleted with it, so a changeset that a client stores again
  while the pass runs keeps them.
