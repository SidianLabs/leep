### A restore's scratch copy is its own
- **Fixed.** Two restores in one process could name their scratch copy of the
  snapshot the same, from the process id and the clock, and share one
  folder, so one loaded the other's rows. Each scratch copy, and each scratch
  cache of the MCP server's `leep_land_squash`, now gets a new folder named
  with a process-wide counter as well, readable only by its owner on Unix.
- **Fixed.** A restore whose rows differ from the backup's manifest now fails
  before it commits, so nothing is written; it used to report the mismatch
  after the rows were in the destination.
