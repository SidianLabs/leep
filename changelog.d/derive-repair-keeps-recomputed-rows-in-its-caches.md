### A repair builds on the rows it recomputes, not on damaged ones read ahead
- **Fixed.** `repair rederive` in a new process read each window's stored
  generations and root trees ahead into its caches, before recomputing
  them. With one of those rows damaged, the kinds recomputed after it
  read the damaged value from the cache: a damaged generation made the
  repair overwrite sound skiplist rows with wrong ones, and a damaged root
  tree made it fail, or build the history on another tree. Each recomputed
  generation and root tree now replaces what was read ahead, and a read
  ahead no longer replaces a value already cached. `--dry-run` reports
  what a real run does. `verify` was not affected.
