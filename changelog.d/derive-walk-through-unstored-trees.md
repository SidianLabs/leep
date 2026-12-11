### The repack walk goes through trees that are not stored
- **Fixed.** The walk of the automatic delta repack and of consolidation
  (ADR 0107) stopped at any changeset whose tree was not stored: the
  members of a fast-forwarded stack below its tip, and heads set by a
  plain ref update (git mirror imports, a working copy's unlanded commit).
  It now goes through those trees' derived nodes to the history below, so
  consolidation compresses what it should on a busy store, and a stack's
  tip is compressed against the stored tree below the stack. A tree that
  neither is stored nor derives ends the walk there with a warning instead
  of failing the repack.
