### Blame warmer asks for memory before it reads
- **Changed.** The blame warmer asks for room in `--blame-memory` from the
  file sizes and the cached blame's line count before it reads a pair's
  texts, and skips the file without reading them when there is none.
