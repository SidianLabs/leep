### `leep checks ref` escapes the head's check summaries too
- **Fixed.** The head results that `leep checks ref` prints (`head:` and one
  line per result) now escape control and bidirectional characters in a
  summary or URL, as `leep checks status` does, so a CI-written summary
  cannot print a line of its own there either.
