### `verify` reads a directory's search rows together
- **Changed.** `leep-server verify --full` reads the search rows of a
  directory's files in batches of 256 instead of one at a time, and its
  read-only view of the store passes batched reads on.
- **Fixed.** `leep-soak` stamps a violation judged on the whole run with the
  time the run ended, not the time the final verify finished.
