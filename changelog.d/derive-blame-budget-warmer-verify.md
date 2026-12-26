### Blame warmer and verify within the blame memory budget
- **Changed.** The blame warmer asks for room in `--blame-memory` from the
  file sizes and the cached blame's line count before it reads a pair's
  texts, and skips the file without reading them when there is none.
- **Changed.** `verify` recomputes blame rows within the blame memory
  budget of the process it runs in. Its recomputations wait outside the
  queue, behind every blame, and the server stopping ends the wait.
