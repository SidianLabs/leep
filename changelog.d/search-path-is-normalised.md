### Search paths with empty or `.` components
- **Fixed.** A search's `path` drops empty and `.` components, so
  `path=src//lib` and `path=./src` search what they name. The first failed
  with 400 after the first file it scanned, and the second found nothing.
  A server that bounds searches by its index also plans them by the path
  they name, so `./src` waits for the indexer or answers from an indexed
  ancestor as `src` does. A `..` component still finds nothing.
- **Docs.** ADR 0014 no longer says a pattern cannot take unbounded time:
  the regex engine is linear in the text, but nothing bounds the CPU time
  of a scan.
