### A path scope holds for a root and everything it spawns
- **Changed.** For a caller with a path scope (`paths` on a token, ADR 0112),
  the unlanded work of every identity under the same root now counts as the
  caller's own, not only that of the caller and its descendants (ADR 0125).
