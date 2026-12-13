### `leep checks ref` head results: escaped, and never hide a red exit
- **Fixed.** The head results that `leep checks ref` prints (`head:` and one
  line per result) now escape control and bidirectional characters in a
  summary or URL, as `leep checks status` does, so a CI-written summary
  cannot print a line of its own there either.
- **Fixed.** When the ref is red and reading the head's own results then
  fails, `leep checks ref` reports that on stderr and still exits 1; it
  used to exit with the transport error's code (3 or 4), hiding the red.
