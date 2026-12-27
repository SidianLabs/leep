### SQLite lands faster under many agents
- **Changed.** Writers of one server take turns at SQLite's write lock
  instead of sleeping and asking again, and plain writes that wait together
  share one commit. Small test programs on the server's machine, 64 at once,
  landed 20,000 changes in 49 s instead of 86 s on 8 CPUs, and in 61 s
  instead of 88 s with the server on the two threads of one core. An answer
  still follows the sync of the commit that holds its rows (ADR 0151).
- **Added.** `leep_meta_sqlite_joined_writes`, the writes each such commit
  held.
- **Fixed.** Reading the ref log of one ref uses its index on SQLite too,
  so a ref that has not moved lately no longer reads the whole log.
