### The repack walk goes through trees that are not stored
- **Fixed.** The walk of the automatic delta repack and of consolidation
  (ADR 0107) stopped at any changeset whose tree was not stored: the
  members of a fast-forwarded stack below its tip, and heads set by a
  plain ref update (git mirror imports, a working copy's unlanded commit).
  It now goes through those trees' derived nodes to the history below, so
  consolidation compresses what it should on a busy store, and a stack's
  tip is compressed against the stored tree below the stack. A tree the
  walk cannot read or derive (a corrupt node included) ends the walk there,
  or is only lost as a base, with a warning instead of failing every
  repack; consolidation does not remember the figures of a walk cut
  short, and walks it again only after a back-off.
