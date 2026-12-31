### A damaged history pack position is refused, not wrapped
- **Fixed.** Decoding a path-history pack added a position step to the
  previous position before checking it, so a step too large for the sum
  panicked in a build with overflow checks, and in a release build wrapped
  into a wrong position, or an earlier one, that passed the range check.
  The step is now checked first, and every such value is refused as
  "position out of range". Valid packs decode as before; the format is
  unchanged. Found by the `history_node` fuzz target, whose corpus now holds
  the input.
