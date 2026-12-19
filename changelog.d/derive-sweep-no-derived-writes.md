### The changeset sweep's mark stores no derived row
- **Fixed.** `gc --unreachable`'s mark derived and stored a changeset's
  `generation` row when it was missing (as after the compactor retired
  it), from what the sweep read. A damaged read there left a wrong row
  that every later ancestry answer used. The mark now reads generations
  only, computes a missing one in memory, and keeps what it cannot know;
  a ref head whose generation does not follow from its parents' stops the
  mark. It walks heads and attestation names in order, so a fault test's
  seed fixes its run.
