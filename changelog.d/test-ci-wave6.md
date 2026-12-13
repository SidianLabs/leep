### `leep checks post` warns about stale heads
- **Added.** `leep checks post` warns on stderr, `warning: ID is not the
  head of any ref`, when the changeset it posts for has been landed over
  (no ref but `green/*` has it as head). The result is still recorded; the
  warning tells CI that fell behind to test the current head as well.
