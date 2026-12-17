### `verify --full` is much faster on long histories
- **Changed.** `leep-server verify --full` reads the search rows of a
  directory's files together instead of one at a time, and keeps the
  combined filters of small runs of files, so checking the next version of
  a directory redoes only the run that changed. What it checks and reports
  is the same.
- **Fixed.** `leep-soak` stamps a violation judged on the whole run with the
  time the run ended, not the time the final verify finished.
