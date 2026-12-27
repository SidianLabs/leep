### A conflict over a file the agent moved says where to start
- **Fixed.** Where a conflict has `renamed`, the guidance of
  `leep_commit_and_land` and `leep_resolve_and_land` always said to start
  from `renamed.to` at `onto`. When the agent's own change made the move,
  that file is not at `onto`, and `leep_read_file` answered not found. The
  guidance now names, for each such conflict, the file and revision to
  start from by the side that moved it: `renamed.to` at `onto` where the
  ref moved it, the agent's own `renamed.to` (in its changeset) plus the
  ref's edit at the old path where the agent moved it.
