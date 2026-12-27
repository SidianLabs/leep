### A restore's scratch copy is its own
- **Fixed.** Two restores in one process could name their scratch copy of the
  snapshot the same, from the process id and the clock, and share one
  folder, so one loaded the other's rows. Each scratch copy, and each scratch
  cache of the MCP server's `leep_land_squash`, now gets a new folder named
  with a process-wide counter as well, readable only by its owner on Unix.
- **Fixed.** A restore whose rows differ from the backup's manifest now fails
  before it commits, so no metadata is restored; it used to report the
  mismatch after the rows were in the destination. A restore into
  PostgreSQL that stops before it commits no longer leaves the ref log,
  note and review request counters below the rows that are back: a restore
  never lowers them.
- **Fixed.** The scratch copy of a read-only snapshot is writable by its
  owner, so an older schema is migrated in it, and the restore closes the
  copy before removing it, which Windows needs to remove it.
